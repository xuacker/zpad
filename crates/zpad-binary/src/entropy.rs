//! Shannon entropy and a coarse data classification.

use std::fmt;

/// A coarse interpretation of the entropy of a byte window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DataClass {
    Uniform,
    PlainText,
    StructuredBinary,
    Executable,
    Compressed,
    EncryptedOrRandom,
}

impl DataClass {
    fn from_entropy(value: f64) -> Self {
        if value < 1.0 {
            Self::Uniform
        } else if value < 3.5 {
            Self::PlainText
        } else if value < 5.0 {
            Self::StructuredBinary
        } else if value < 6.5 {
            Self::Executable
        } else if value < 7.5 {
            Self::Compressed
        } else {
            Self::EncryptedOrRandom
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Uniform => "Uniform / padding",
            Self::PlainText => "Plain text / structured",
            Self::StructuredBinary => "Structured binary",
            Self::Executable => "Executable / multimedia",
            Self::Compressed => "Compressed",
            Self::EncryptedOrRandom => "Encrypted / random",
        }
    }
}

impl fmt::Display for DataClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Entropy summary for one contiguous byte range.
#[derive(Clone, Debug)]
pub struct EntropyReport {
    /// Shannon entropy in bits per byte, in the range 0.0–8.0.
    pub entropy: f64,
    /// Number of distinct byte values present.
    pub unique_bytes: u16,
    pub data_class: DataClass,
}

pub fn entropy(data: &[u8]) -> EntropyReport {
    if data.is_empty() {
        return EntropyReport {
            entropy: 0.0,
            unique_bytes: 0,
            data_class: DataClass::Uniform,
        };
    }

    let mut frequency = [0u64; 256];
    for &byte in data {
        frequency[byte as usize] += 1;
    }
    let unique_bytes = frequency.iter().filter(|&&count| count > 0).count() as u16;
    let len = data.len() as f64;
    let mut value = 0.0;
    for &count in &frequency {
        if count > 0 {
            let probability = count as f64 / len;
            value -= probability * probability.log2();
        }
    }
    EntropyReport {
        entropy: value,
        unique_bytes,
        data_class: DataClass::from_entropy(value),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_is_uniform() {
        let report = entropy(&[]);
        assert_eq!(report.entropy, 0.0);
        assert_eq!(report.unique_bytes, 0);
        assert_eq!(report.data_class, DataClass::Uniform);
    }

    #[test]
    fn single_value_is_zero_entropy() {
        let report = entropy(&[0xAA; 4096]);
        assert!(report.entropy < 0.001);
        assert_eq!(report.unique_bytes, 1);
    }

    #[test]
    fn all_values_have_eight_bits() {
        let data: Vec<u8> = (0..=255).cycle().take(256 * 32).collect();
        let report = entropy(&data);
        assert!((report.entropy - 8.0).abs() < 0.001);
        assert_eq!(report.unique_bytes, 256);
        assert_eq!(report.data_class, DataClass::EncryptedOrRandom);
    }

    #[test]
    fn text_is_low_entropy() {
        let report = entropy(b"hello hello hello hello hello hello\n");
        assert!((1.0..3.5).contains(&report.entropy));
        assert_eq!(report.data_class, DataClass::PlainText);
    }
}
