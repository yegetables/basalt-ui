//! Pure pre-download VRAM/RAM fit estimation.
//!
//! The estimator is deliberately heuristic and informational only: it helps
//! the UI warn the user about likely memory pressure, but it must **never**
//! block model launch.

/// How a candidate model is expected to fit into available memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FitLevel {
    /// Total footprint uses less than ~90% of free VRAM: comfortable fit.
    FitsVram,
    /// Total footprint fits in free VRAM but leaves little headroom.
    TightVram,
    /// VRAM is insufficient, but weights + KV cache + overhead fit in
    /// VRAM plus available system RAM (CPU offload expected).
    OffloadRam,
    /// The model exceeds both free VRAM and available RAM.
    ExceedsBoth,
}

/// A computed estimate of a model's runtime memory footprint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VramEstimate {
    /// Estimated weight footprint in MiB (derived from file size).
    pub weights_mib: u64,
    /// Estimated KV cache footprint in MiB for the requested context.
    pub kv_cache_mib: u64,
    /// Estimated runtime overhead (activations, buffers, misc) in MiB.
    pub overhead_mib: u64,
    /// Total estimated footprint in MiB.
    pub total_mib: u64,
    /// The resulting fit classification.
    pub fit: FitLevel,
}

/// Estimates whether a model of `file_size_bytes` will fit given the
/// requested `context_len` and the machine's `free_vram_mib` /
/// `available_ram_mib`.
///
/// This is a heuristic: weights are approximated from the file size, the KV
/// cache from a fixed per-token budget, and overhead as 10% of weights
/// clamped to `[256, 1536]` MiB. It is informational only and never blocks
/// launch.
pub fn estimate_fit(
    file_size_bytes: u64,
    context_len: u32,
    free_vram_mib: u64,
    available_ram_mib: u64,
) -> VramEstimate {
    let weights_mib = file_size_bytes.div_ceil(1024 * 1024);
    let kv_cache_mib = (u64::from(context_len) * 16).div_ceil(1024);
    let overhead_mib = (weights_mib / 10).clamp(256, 1536);
    let total_mib = weights_mib + kv_cache_mib + overhead_mib;

    let fit = if free_vram_mib > 0 && total_mib * 10 <= free_vram_mib * 9 {
        FitLevel::FitsVram
    } else if free_vram_mib > 0 && total_mib <= free_vram_mib {
        FitLevel::TightVram
    } else if total_mib <= free_vram_mib.saturating_add(available_ram_mib) {
        FitLevel::OffloadRam
    } else {
        FitLevel::ExceedsBoth
    };

    VramEstimate {
        weights_mib,
        kv_cache_mib,
        overhead_mib,
        total_mib,
        fit,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 4 GiB weights + 4 KiB KV + clamped overhead should fit comfortably
    /// in 8 GiB of free VRAM.
    #[test]
    fn fits_vram() {
        let est = estimate_fit(4 * 1024 * 1024 * 1024, 256, 8 * 1024, 16 * 1024);
        assert_eq!(est.weights_mib, 4096);
        assert_eq!(est.kv_cache_mib, 4);
        assert_eq!(est.overhead_mib, 409);
        assert_eq!(est.total_mib, 4096 + 4 + 409);
        assert_eq!(est.fit, FitLevel::FitsVram);
    }

    /// A footprint just under free VRAM (but above the 90% comfort line)
    /// is classified as a tight fit.
    #[test]
    fn tight_vram() {
        // weights 1000 MiB -> overhead clamped to 256; kv for 4096 ctx = 64
        // total = 1320 MiB; free VRAM = 1400 MiB -> 13200 > 12600, but
        // 1320 <= 1400 => TightVram.
        let est = estimate_fit(1000 * 1024 * 1024, 4096, 1400, 0);
        assert_eq!(est.total_mib, 1320);
        assert_eq!(est.fit, FitLevel::TightVram);
    }

    /// No usable VRAM but enough RAM => offload; tiny VRAM + tiny RAM =>
    /// exceeds both.
    #[test]
    fn offload_and_exceeds() {
        let est = estimate_fit(4 * 1024 * 1024 * 1024, 256, 0, 8 * 1024);
        assert_eq!(est.fit, FitLevel::OffloadRam);

        let est = estimate_fit(64 * 1024 * 1024 * 1024, 8192, 512, 1024);
        assert_eq!(est.fit, FitLevel::ExceedsBoth);
    }
}
