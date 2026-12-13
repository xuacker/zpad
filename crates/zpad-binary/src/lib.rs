//! Binary data inspection for ZPad's hex view.
//!
//! The analysis is deliberately bounded and allocation-free apart from the
//! signature list: it is safe to run on the full 64 MiB hex buffer in a
//! background task. It does not replace a format parser; it provides fast
//! forensic hints (entropy, magic bytes and byte distribution).

mod distribution;
mod entropy;
mod signature;

pub use distribution::{ByteDistribution, byte_distribution};
pub use entropy::{DataClass, EntropyReport, entropy};
pub use signature::{Confidence, SignatureMatch, detect_signature};

/// A combined report for the current hex selection or whole document.
#[derive(Clone, Debug)]
pub struct AnalysisReport {
    pub size: usize,
    pub entropy: EntropyReport,
    pub signatures: Vec<SignatureMatch>,
    pub distribution: ByteDistribution,
}

/// Runs all bounded analyses over `data`.
pub fn analyze(data: &[u8]) -> AnalysisReport {
    AnalysisReport {
        size: data.len(),
        entropy: entropy(data),
        signatures: detect_signature(data),
        distribution: byte_distribution(data),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combined_report_has_all_sections() {
        let data = b"\x89PNG\r\n\x1a\nhello";
        let report = analyze(data);
        assert_eq!(report.size, data.len());
        assert!(report.entropy.entropy >= 0.0);
        assert_eq!(report.distribution.histogram[0x89], 1);
        assert!(report.signatures.iter().any(|sig| sig.name == "PNG"));
    }
}
