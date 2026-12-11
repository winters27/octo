pub(crate) fn blackman_harris(n: usize) -> Vec<f64> {
    if n == 0 {
        return Vec::new();
    }
    if n == 1 {
        return vec![1.0];
    }
    let denom = (n - 1) as f64;
    (0..n)
        .map(|i| {
            let x = 2.0 * std::f64::consts::PI * i as f64 / denom;
            0.35875 - 0.48829 * x.cos() + 0.14128 * (2.0 * x).cos() - 0.01168 * (3.0 * x).cos()
        })
        .collect()
}

pub(crate) fn fft(re: &mut [f64], im: &mut [f64]) {
    let n = re.len();
    assert!(n != 0 && n.is_power_of_two(), "the length must be a power of two");
    assert_eq!(im.len(), n, "real and imaginary buffers must match in length");

    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }

    let mut length = 2;
    while length <= n {
        let angle = -2.0 * std::f64::consts::PI / length as f64;
        let step_re = angle.cos();
        let step_im = angle.sin();
        let mut i = 0;
        while i < n {
            let (mut w_re, mut w_im) = (1f64, 0f64);
            for k in 0..length / 2 {
                let a = i + k;
                let b = a + length / 2;
                let t_re = re[b] * w_re - im[b] * w_im;
                let t_im = re[b] * w_im + im[b] * w_re;
                re[b] = re[a] - t_re;
                im[b] = im[a] - t_im;
                re[a] += t_re;
                im[a] += t_im;
                let next = w_re * step_re - w_im * step_im;
                w_im = w_re * step_im + w_im * step_re;
                w_re = next;
            }
            i += length;
        }
        length <<= 1;
    }
}

pub(crate) fn decode_f32le(bytes: &[u8]) -> Vec<f32> {
    bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|chunk| f32::from_le_bytes(*chunk))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blackman_harris_edge_and_symmetry() {
        assert!(blackman_harris(0).is_empty());
        assert_eq!(blackman_harris(1), vec![1.0]);
        let w = blackman_harris(64);
        assert_eq!(w.len(), 64);
        assert!((w[0] - w[63]).abs() < 1e-12);
        assert!((w[15] - w[48]).abs() < 1e-12);
        assert!(w[32] > 0.99);
    }

    #[test]
    fn decode_f32le_ignores_trailing_partial_bytes() {
        let mut raw = Vec::new();
        raw.extend_from_slice(&0.5f32.to_le_bytes());
        raw.extend_from_slice(&(-0.25f32).to_le_bytes());
        raw.extend_from_slice(&[0xAA, 0xBB]);
        assert_eq!(decode_f32le(&raw), vec![0.5, -0.25]);
    }
}
