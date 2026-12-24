pub(super) const COS_FLOOR: f64 = 0.40;

// Scaling by the largest component first keeps norms finite even for very
// large or subnormal, but valid, JSON numbers. A zero vector stays zero.
pub(super) fn normalize(mut v: Vec<f64>) -> Vec<f64> {
    let scale = v.iter().fold(0.0_f64, |s, x| s.max(x.abs()));
    if scale != 0.0 {
        for x in &mut v {
            *x /= scale;
        }
        let norm = v.iter().map(|x| x * x).sum::<f64>().sqrt();
        for x in &mut v {
            *x /= norm;
        }
    }
    v
}

/// Inputs are normalized at the store/query boundary, including a common dimension check.
pub(super) fn cosine(a: &[f64], b: &[f64]) -> f64 {
    assert_eq!(a.len(), b.len(), "validated embedding dimensions");
    a.iter()
        .zip(b)
        .map(|(x, y)| x * y)
        .sum::<f64>()
        .clamp(-1.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cosine_handles_zero_and_extreme_finite_vectors() {
        assert_eq!(
            cosine(&normalize(vec![0., 0.]), &normalize(vec![1., 0.])),
            0.0
        );
        assert_eq!(
            cosine(
                &normalize(vec![f64::MAX, 0.]),
                &normalize(vec![-f64::MIN_POSITIVE, 0.])
            ),
            -1.0
        );
    }
}
