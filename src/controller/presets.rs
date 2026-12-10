//! Preset selection and cycling rules derived from confirmed/desired DPI.

/// Derive the next preset DPI from `reference_dpi` preserving user preset order and wraparound.
///
/// - If `reference_dpi` matches a preset at index `i`, returns `presets[(i + 1) % presets.len()]`.
/// - Otherwise returns the first preset in list order strictly greater than `reference_dpi`,
///   wrapping around to `presets[0]` if none is greater.
pub fn next_preset(presets: &[u16], reference_dpi: u16) -> Option<u16> {
    if presets.is_empty() {
        return None;
    }

    if let Some(idx) = presets.iter().position(|&p| p == reference_dpi) {
        return Some(presets[(idx + 1) % presets.len()]);
    }

    presets
        .iter()
        .copied()
        .find(|&p| p > reference_dpi)
        .or_else(|| presets.first().copied())
}
