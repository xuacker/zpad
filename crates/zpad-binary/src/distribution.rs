//! Byte-frequency distribution for the analysis panel.

/// A 256-bin byte histogram plus the ratios ZPad shows directly.
#[derive(Clone, Debug)]
pub struct ByteDistribution {
    pub histogram: [u64; 256],
    pub null_ratio: f64,
    pub printable_ratio: f64,
    pub high_byte_ratio: f64,
}

pub fn byte_distribution(data: &[u8]) -> ByteDistribution {
    let mut histogram = [0u64; 256];
    for &byte in data {
        histogram[byte as usize] += 1;
    }
    if data.is_empty() {
        return ByteDistribution {
            histogram,
            null_ratio: 0.0,
            printable_ratio: 0.0,
            high_byte_ratio: 0.0,
        };
    }
    let len = data.len() as f64;
    let nulls = histogram[0] as f64;
    let printable = histogram[0x20..=0x7E].iter().sum::<u64>() as f64;
    let high = histogram[0x80..].iter().sum::<u64>() as f64;
    ByteDistribution {
        histogram,
        null_ratio: nulls / len,
        printable_ratio: printable / len,
        high_byte_ratio: high / len,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ratios_match_histogram() {
        let distribution = byte_distribution(&[0, 0, b'A', b'B', 0x80, 0xFF]);
        assert_eq!(distribution.histogram[0], 2);
        assert_eq!(distribution.histogram[b'A' as usize], 1);
        assert!((distribution.null_ratio - 2.0 / 6.0).abs() < 1e-9);
        assert!((distribution.printable_ratio - 2.0 / 6.0).abs() < 1e-9);
        assert!((distribution.high_byte_ratio - 2.0 / 6.0).abs() < 1e-9);
    }

    #[test]
    fn empty_has_zero_ratios() {
        let distribution = byte_distribution(&[]);
        assert_eq!(distribution.histogram.iter().sum::<u64>(), 0);
        assert_eq!(distribution.null_ratio, 0.0);
        assert_eq!(distribution.printable_ratio, 0.0);
        assert_eq!(distribution.high_byte_ratio, 0.0);
    }
}
