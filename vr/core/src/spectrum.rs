pub struct Fft {
    cosines: Vec<f64>,
    sines: Vec<f64>,
    reversed: Vec<usize>,
}

impl Fft {
    pub fn new(size: usize) -> Fft {
        assert!(size.is_power_of_two() && size > 1, "{size} is not a power of two above 1");
        let angle = |index: usize| -2.0 * std::f64::consts::PI * index as f64 / size as f64;
        let bits = size.trailing_zeros();
        Fft {
            cosines: (0..size / 2).map(|index| angle(index).cos()).collect(),
            sines: (0..size / 2).map(|index| angle(index).sin()).collect(),
            reversed: (0..size).map(|index| index.reverse_bits() >> (usize::BITS - bits)).collect(),
        }
    }

    pub fn transform(&self, re: &mut [f64], im: &mut [f64]) {
        let size = self.reversed.len();
        for (index, &source) in self.reversed.iter().enumerate() {
            if index < source {
                re.swap(index, source);
                im.swap(index, source);
            }
        }
        let mut span = 2;
        while span <= size {
            let half = span / 2;
            let stride = size / span;
            for start in (0..size).step_by(span) {
                for k in 0..half {
                    let (cos, sin) = (self.cosines[k * stride], self.sines[k * stride]);
                    let (a, b) = (start + k, start + k + half);
                    let tr = re[b] * cos - im[b] * sin;
                    let ti = re[b] * sin + im[b] * cos;
                    re[b] = re[a] - tr;
                    im[b] = im[a] - ti;
                    re[a] += tr;
                    im[a] += ti;
                }
            }
            span <<= 1;
        }
    }
}

pub fn mel(hz: f64) -> f64 {
    1127.0 * (1.0 + hz / 700.0).ln()
}

/// Triangular filters evenly spaced in mel from `lowest` to `highest` Hz over the first half of a `size`-point
/// transform at `rate`, each as its first bin and its weights from there.
pub fn triangles(rate: usize, size: usize, bands: usize, lowest: f64, highest: f64) -> Vec<(usize, Vec<f64>)> {
    let low = mel(lowest);
    let step = (mel(highest) - low) / (bands + 1) as f64;
    (0..bands)
        .map(|band| {
            let (left, center, right) = (low + band as f64 * step, low + (band + 1) as f64 * step, low + (band + 2) as f64 * step);
            let weights: Vec<f64> = (0..size / 2)
                .map(|index| {
                    let m = mel((index * rate) as f64 / size as f64);
                    if m <= left || m >= right { 0.0 } else if m <= center { (m - left) / (center - left) } else { (right - m) / (right - center) }
                })
                .collect();
            let first = weights.iter().position(|&weight| weight > 0.0).unwrap();
            let last = weights.iter().rposition(|&weight| weight > 0.0).unwrap();
            (first, weights[first..=last].to_vec())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tone_lands_in_its_bin() {
        let size = 64;
        let mut re: Vec<f64> = (0..size).map(|n| (2.0 * std::f64::consts::PI * 5.0 * n as f64 / size as f64).cos()).collect();
        let mut im = vec![0.0; size];
        Fft::new(size).transform(&mut re, &mut im);
        let power: Vec<f64> = re.iter().zip(&im).map(|(re, im)| re * re + im * im).collect();
        for (bin, &value) in power.iter().enumerate() {
            let expected = if bin == 5 || bin == size - 5 { (size * size / 4) as f64 } else { 0.0 };
            assert!((value - expected).abs() < 1e-6, "bin {bin}: {value}");
        }
    }
}
