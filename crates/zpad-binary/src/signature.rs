//! Magic-byte detection for common file formats.
//!
//! Only signatures with a fixed offset are checked. This keeps the analysis
//! O(number of signatures) instead of scanning the whole buffer for every
//! format, and matches what a hex inspector can usefully claim without a
//! full container parser.

/// How strongly a fixed magic-byte match identifies the format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Confidence {
    Definite,
    Likely,
}

impl Confidence {
    pub fn label(self) -> &'static str {
        match self {
            Self::Definite => "definite",
            Self::Likely => "likely",
        }
    }
}

#[derive(Clone, Debug)]
pub struct SignatureMatch {
    pub offset: usize,
    pub name: &'static str,
    pub mime: &'static str,
    pub confidence: Confidence,
}

struct Magic {
    offset: usize,
    bytes: &'static [u8],
    name: &'static str,
    mime: &'static str,
    confidence: Confidence,
}

use Confidence::{Definite, Likely};

const MAGIC: &[Magic] = &[
    Magic {
        offset: 0,
        bytes: b"\x89PNG\r\n\x1a\n",
        name: "PNG",
        mime: "image/png",
        confidence: Definite,
    },
    Magic {
        offset: 0,
        bytes: b"\xff\xd8\xff",
        name: "JPEG",
        mime: "image/jpeg",
        confidence: Definite,
    },
    Magic {
        offset: 0,
        bytes: b"GIF87a",
        name: "GIF87a",
        mime: "image/gif",
        confidence: Definite,
    },
    Magic {
        offset: 0,
        bytes: b"GIF89a",
        name: "GIF89a",
        mime: "image/gif",
        confidence: Definite,
    },
    Magic {
        offset: 0,
        bytes: b"BM",
        name: "BMP",
        mime: "image/bmp",
        confidence: Likely,
    },
    Magic {
        offset: 0,
        bytes: b"RIFF",
        name: "RIFF",
        mime: "application/octet-stream",
        confidence: Definite,
    },
    Magic {
        offset: 8,
        bytes: b"WEBP",
        name: "WebP",
        mime: "image/webp",
        confidence: Definite,
    },
    Magic {
        offset: 0,
        bytes: b"II*\x00",
        name: "TIFF (little-endian)",
        mime: "image/tiff",
        confidence: Definite,
    },
    Magic {
        offset: 0,
        bytes: b"MM\x00*",
        name: "TIFF (big-endian)",
        mime: "image/tiff",
        confidence: Definite,
    },
    Magic {
        offset: 0,
        bytes: b"\x00\x00\x01\x00",
        name: "ICO",
        mime: "image/x-icon",
        confidence: Likely,
    },
    Magic {
        offset: 0,
        bytes: b"PK\x03\x04",
        name: "ZIP / JAR / DOCX",
        mime: "application/zip",
        confidence: Definite,
    },
    Magic {
        offset: 0,
        bytes: b"\x1f\x8b",
        name: "gzip",
        mime: "application/gzip",
        confidence: Definite,
    },
    Magic {
        offset: 0,
        bytes: b"BZh",
        name: "bzip2",
        mime: "application/x-bzip2",
        confidence: Definite,
    },
    Magic {
        offset: 0,
        bytes: b"\xfd7zXZ\x00",
        name: "XZ",
        mime: "application/x-xz",
        confidence: Definite,
    },
    Magic {
        offset: 0,
        bytes: b"7z\xbc\xaf\x27\x1c",
        name: "7-Zip",
        mime: "application/x-7z-compressed",
        confidence: Definite,
    },
    Magic {
        offset: 0,
        bytes: b"\x28\xb5\x2f\xfd",
        name: "Zstandard",
        mime: "application/zstd",
        confidence: Definite,
    },
    Magic {
        offset: 0,
        bytes: b"Rar!\x1a\x07",
        name: "RAR",
        mime: "application/vnd.rar",
        confidence: Definite,
    },
    Magic {
        offset: 0,
        bytes: b"\x7fELF",
        name: "ELF",
        mime: "application/x-elf",
        confidence: Definite,
    },
    Magic {
        offset: 0,
        bytes: b"MZ",
        name: "PE / MZ",
        mime: "application/vnd.microsoft.portable-executable",
        confidence: Likely,
    },
    Magic {
        offset: 0,
        bytes: b"\xfe\xed\xfa\xce",
        name: "Mach-O 32-bit",
        mime: "application/x-mach-binary",
        confidence: Definite,
    },
    Magic {
        offset: 0,
        bytes: b"\xfe\xed\xfa\xcf",
        name: "Mach-O 64-bit",
        mime: "application/x-mach-binary",
        confidence: Definite,
    },
    Magic {
        offset: 0,
        bytes: b"\xcf\xfa\xed\xfe",
        name: "Mach-O 64-bit (reversed)",
        mime: "application/x-mach-binary",
        confidence: Definite,
    },
    Magic {
        offset: 0,
        bytes: b"\xca\xfe\xba\xbe",
        name: "Mach-O universal / Java class",
        mime: "application/x-mach-binary",
        confidence: Likely,
    },
    Magic {
        offset: 0,
        bytes: b"\x00asm",
        name: "WebAssembly",
        mime: "application/wasm",
        confidence: Definite,
    },
    Magic {
        offset: 0,
        bytes: b"%PDF",
        name: "PDF",
        mime: "application/pdf",
        confidence: Definite,
    },
    Magic {
        offset: 0,
        bytes: b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1",
        name: "OLE2 (DOC/XLS/PPT)",
        mime: "application/x-ole-storage",
        confidence: Definite,
    },
    Magic {
        offset: 0,
        bytes: b"SQLite format 3\x00",
        name: "SQLite",
        mime: "application/vnd.sqlite3",
        confidence: Definite,
    },
    Magic {
        offset: 0,
        bytes: b"ID3",
        name: "MP3 (ID3)",
        mime: "audio/mpeg",
        confidence: Definite,
    },
    Magic {
        offset: 0,
        bytes: b"OggS",
        name: "Ogg",
        mime: "audio/ogg",
        confidence: Definite,
    },
    Magic {
        offset: 0,
        bytes: b"fLaC",
        name: "FLAC",
        mime: "audio/flac",
        confidence: Definite,
    },
    Magic {
        offset: 4,
        bytes: b"ftyp",
        name: "MP4 / MOV",
        mime: "video/mp4",
        confidence: Definite,
    },
    Magic {
        offset: 0,
        bytes: b"\x1a\x45\xdf\xa3",
        name: "Matroska / WebM",
        mime: "video/x-matroska",
        confidence: Definite,
    },
    Magic {
        offset: 0,
        bytes: b"\x00\x01\x00\x00",
        name: "TrueType font",
        mime: "font/ttf",
        confidence: Likely,
    },
    Magic {
        offset: 0,
        bytes: b"OTTO",
        name: "OpenType font",
        mime: "font/otf",
        confidence: Definite,
    },
    Magic {
        offset: 0,
        bytes: b"wOFF",
        name: "WOFF",
        mime: "font/woff",
        confidence: Definite,
    },
    Magic {
        offset: 0,
        bytes: b"wOF2",
        name: "WOFF2",
        mime: "font/woff2",
        confidence: Definite,
    },
    Magic {
        offset: 0,
        bytes: b"GIMP",
        name: "GIMP XCF",
        mime: "image/x-xcf",
        confidence: Likely,
    },
    Magic {
        offset: 0,
        bytes: b"Cr24",
        name: "Chrome extension",
        mime: "application/x-chrome-extension",
        confidence: Likely,
    },
];

pub fn detect_signature(data: &[u8]) -> Vec<SignatureMatch> {
    let mut matches = Vec::new();
    for magic in MAGIC {
        let end = magic.offset + magic.bytes.len();
        if data.len() >= end && data[magic.offset..end] == *magic.bytes {
            matches.push(SignatureMatch {
                offset: magic.offset,
                name: magic.name,
                mime: magic.mime,
                confidence: magic.confidence,
            });
        }
    }
    matches.sort_by_key(|matched| matched.offset);
    matches
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_common_formats() {
        let png = b"\x89PNG\r\n\x1a\n....";
        assert!(detect_signature(png).iter().any(|s| s.name == "PNG"));

        let elf = b"\x7fELF\x02\x01\x01";
        assert!(detect_signature(elf).iter().any(|s| s.name == "ELF"));

        let wasm = b"\x00asm\x01\x00\x00\x00";
        assert!(
            detect_signature(wasm)
                .iter()
                .any(|s| s.name == "WebAssembly")
        );
    }

    #[test]
    fn detects_webp_at_offset_eight() {
        let mut data = vec![0u8; 16];
        data[..4].copy_from_slice(b"RIFF");
        data[8..12].copy_from_slice(b"WEBP");
        let found = detect_signature(&data);
        assert!(found.iter().any(|s| s.name == "WebP" && s.offset == 8));
    }

    #[test]
    fn no_signature_for_short_or_unknown_data() {
        assert!(detect_signature(b"").is_empty());
        assert!(detect_signature(b"\x01\x02\x03\x04").is_empty());
    }
}
