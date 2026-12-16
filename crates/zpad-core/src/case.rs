//! Case-preserving replacement helpers.

/// Applies the letter case of the matched text to `replacement`:
/// `UPPER` -> uppercase, `lower` -> lowercase, `Title` -> capitalized,
/// mixed/uncased -> unchanged.
pub fn preserve_case(original: &str, replacement: &str) -> String {
    let letters: Vec<char> = original.chars().filter(|ch| ch.is_alphabetic()).collect();
    if letters.is_empty() || replacement.is_empty() {
        return replacement.to_string();
    }
    if letters.iter().all(|ch| ch.is_uppercase()) {
        return replacement.to_uppercase();
    }
    if letters.iter().all(|ch| ch.is_lowercase()) {
        return replacement.to_lowercase();
    }
    let first_letter_upper = original
        .chars()
        .find(|ch| ch.is_alphabetic())
        .is_some_and(|ch| ch.is_uppercase());
    let rest_lower = original
        .chars()
        .filter(|ch| ch.is_alphabetic())
        .skip(1)
        .all(|ch| ch.is_lowercase());
    if first_letter_upper && rest_lower {
        let mut out = String::new();
        let mut seen_letter = false;
        for ch in replacement.chars() {
            if ch.is_alphabetic() {
                if !seen_letter {
                    seen_letter = true;
                    out.extend(ch.to_uppercase());
                } else {
                    out.extend(ch.to_lowercase());
                }
            } else {
                out.push(ch);
            }
        }
        return out;
    }
    replacement.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_standard_case_forms() {
        assert_eq!(preserve_case("FOO", "bar"), "BAR");
        assert_eq!(preserve_case("foo", "BAR"), "bar");
        assert_eq!(preserve_case("Foo", "hello world"), "Hello world");
        assert_eq!(preserve_case("fooBar", "baz"), "baz");
        assert_eq!(preserve_case("123", "baz"), "baz");
        assert_eq!(preserve_case("Foo", "bAz"), "Baz");
    }
}
