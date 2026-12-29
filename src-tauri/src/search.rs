use once_cell::sync::Lazy;
use regex::Regex;
use unicode_normalization::UnicodeNormalization;

/// Indexed search representation of a game name.
#[derive(Debug, Clone, Default)]
pub struct SearchName {
    /// Name lowercased verbatim (after NFKC normalisation).
    pub literal: String,
    /// Same as `literal` but with Roman numeral tokens replaced by Arabic digits.
    /// Empty when no Roman numerals were found (i.e. when it would equal `literal`).
    pub numbered: String,
}

/// Anchored grammar for a valid Roman numeral token (case-insensitive).
/// The `regex` crate does not support lookarounds, so standalone-token
/// detection is done by word tokenisation (see `replace_roman_tokens`) and
/// this pattern only validates that a candidate word is a well-formed
/// subtractive-notation numeral.
static ROMAN_TOKEN_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)^(?:M{0,3})(?:CM|CD|D?C{0,3})(?:XC|XL|L?X{0,3})(?:IX|IV|V?I{0,3})$",
    )
    .unwrap()
});

/// Produce a `SearchName` for `name`.
///
/// 1. NFKC-normalises `name` so that Unicode Roman numeral characters
///    (U+2160–U+216F, e.g. `Ⅰ`–`ⅿ`) are converted to their ASCII equivalents
///    before pattern matching.
/// 2. Builds `literal` = NFKC result lowercased.
/// 3. Replaces every standalone Roman numeral token in the NFKC string with its
///    Arabic digit equivalent to produce `numbered`.
/// 4. If `numbered == literal` (no Roman numerals were present), stores `numbered`
///    as an empty string to signal that no normalisation is needed during search.
pub fn index_game_name(name: &str) -> SearchName {
    // Step 1 — NFKC: "Ⅳ" → "IV", "ⅷ" → "viii", etc.
    let normalised: String = name.nfkc().collect();
    let literal = normalised.to_lowercase();

    // Step 2 — replace standalone Roman numeral tokens with Arabic digits.
    let numbered_raw = replace_roman_tokens(&normalised);
    let numbered_lower = numbered_raw.to_lowercase();

    SearchName {
        numbered: if numbered_lower == literal {
            String::new()
        } else {
            numbered_lower
        },
        literal,
    }
}

/// Replace every standalone Roman numeral token in `input` with its Arabic
/// digit equivalent, leaving all other characters untouched.
///
/// A "token" is a maximal run of alphanumeric-or-`_` characters. A token is a
/// standalone Roman numeral when it consists solely of Roman numeral letters
/// (`MDCLXVI`, any case) and fully matches the Roman numeral grammar. This
/// reproduces the JS implementation's boundary rules: numerals embedded inside
/// larger words ("CIVIL", "halo_ii") or glued to digits ("II2") are left alone.
fn replace_roman_tokens(input: &str) -> String {
    fn flush_word(out: &mut String, word: &mut String) {
        if word.is_empty() {
            return;
        }
        if is_roman_token(word) {
            out.push_str(&roman_to_arabic(&word.to_uppercase()).to_string());
        } else {
            out.push_str(word);
        }
        word.clear();
    }

    let mut out = String::with_capacity(input.len());
    let mut word = String::new();
    for ch in input.chars() {
        if ch.is_alphanumeric() || ch == '_' {
            word.push(ch);
        } else {
            flush_word(&mut out, &mut word);
            out.push(ch);
        }
    }
    flush_word(&mut out, &mut word);
    out
}

/// True when `word` is composed only of Roman numeral letters and is a
/// well-formed Roman numeral (e.g. "II", "xiv", "MCMXCIX" — but not "CIVIL").
fn is_roman_token(word: &str) -> bool {
    word.chars()
        .all(|c| "mdclxviMDCLXVI".contains(c))
        && ROMAN_TOKEN_RE.is_match(word)
}

/// Convert an ASCII Roman numeral string (already uppercased) to its integer value.
/// Uses standard subtractive notation: a smaller value before a larger one is subtracted.
fn roman_to_arabic(s: &str) -> u32 {
    let value_of = |c| match c {
        'I' => 1u32,
        'V' => 5,
        'X' => 10,
        'L' => 50,
        'C' => 100,
        'D' => 500,
        'M' => 1000,
        _ => 0,
    };
    let chars: Vec<char> = s.chars().collect();
    let mut total = 0u32;
    for i in 0..chars.len() {
        let v = value_of(chars[i]);
        let next = if i + 1 < chars.len() {
            value_of(chars[i + 1])
        } else {
            0
        };
        if v < next {
            total = total.saturating_sub(v);
        } else {
            total += v;
        }
    }
    total
}

/// Return a closure that tests whether a `SearchName` matches `filter`.
///
/// Matching rules:
/// - Trim and lowercase `filter`.
/// - Empty filter → always `true`.
/// - If the term contains no digit, match by substring containment against
///   `literal` (and `numbered` when present).
/// - If the term contains a digit, use digit-boundary matching against both
///   variants: the term must occur as a substring such that every contiguous
///   digit run of the term is not adjacent to another digit in the haystack.
///   This means searching "2" matches "Halo II" but never "Halo 12".
///
/// The digit-boundary check is implemented without regex lookarounds because
/// the `regex` crate does not support them; `digit_boundary_contains` performs
/// the equivalent boundary checks manually.
pub fn create_matcher(filter: &str) -> Box<dyn Fn(&SearchName) -> bool + Send + Sync> {
    let term = filter.trim().to_lowercase();

    if term.is_empty() {
        return Box::new(|_: &SearchName| true);
    }

    let term_has_digit = term.chars().any(|c| c.is_ascii_digit());

    Box::new(move |name: &SearchName| {
        if term_has_digit {
            digit_boundary_contains(&name.literal, &term)
                || (!name.numbered.is_empty()
                    && digit_boundary_contains(&name.numbered, &term))
        } else {
            name.literal.contains(term.as_str())
                || (!name.numbered.is_empty() && name.numbered.contains(term.as_str()))
        }
    })
}

/// True when `term` occurs in `haystack` such that each contiguous run of ASCII
/// digits inside the matched occurrence is not preceded or followed by an ASCII
/// digit in `haystack`. Equivalent to a regex built by wrapping every digit run
/// of `term` in `(?<!\d)…(?!\d)` anchors (as the JS implementation does).
fn digit_boundary_contains(haystack: &str, term: &str) -> bool {
    let hay: Vec<char> = haystack.chars().collect();
    let needle: Vec<char> = term.chars().collect();
    if needle.is_empty() || needle.len() > hay.len() {
        return false;
    }

    // Digit-run ranges within `needle`, as (start, end) char indices.
    let digit_runs: Vec<(usize, usize)> = {
        let mut runs = Vec::new();
        let mut start = None;
        for (i, c) in needle.iter().enumerate() {
            if c.is_ascii_digit() {
                if start.is_none() {
                    start = Some(i);
                }
            } else if let Some(s) = start.take() {
                runs.push((s, i));
            }
        }
        if let Some(s) = start {
            runs.push((s, needle.len()));
        }
        runs
    };

    for start in 0..=(hay.len() - needle.len()) {
        if hay[start..start + needle.len()] != needle[..] {
            continue;
        }
        let bounded = digit_runs.iter().all(|&(a, b)| {
            let lo = start + a;
            let hi = start + b;
            (lo == 0 || !hay[lo - 1].is_ascii_digit())
                && (hi == hay.len() || !hay[hi].is_ascii_digit())
        });
        if bounded {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── index_game_name ──────────────────────────────────────────────────────

    #[test]
    fn no_roman_numerals_numbered_is_empty() {
        let sn = index_game_name("Portal 2");
        assert_eq!(sn.literal, "portal 2");
        assert_eq!(sn.numbered, "", "no Roman numerals → numbered should be empty");
    }

    #[test]
    fn roman_ii_becomes_2() {
        let sn = index_game_name("Portal II");
        assert_eq!(sn.literal, "portal ii");
        assert_eq!(sn.numbered, "portal 2");
    }

    #[test]
    fn roman_xiv_becomes_14() {
        let sn = index_game_name("Game XIV");
        assert_eq!(sn.numbered, "game 14");
    }

    #[test]
    fn roman_inside_word_not_replaced() {
        // "CIVIL" contains "IV" but it's inside a word — should not be replaced.
        let sn = index_game_name("Civil War");
        assert_eq!(sn.literal, "civil war");
        assert_eq!(sn.numbered, "", "Roman numeral inside word must not be replaced");
    }

    #[test]
    fn roman_adjacent_to_underscore_not_replaced() {
        // JS boundary rules treat `_` as a word character: "halo_ii" must not convert.
        let sn = index_game_name("Halo_II");
        assert_eq!(sn.numbered, "");
    }

    #[test]
    fn roman_adjacent_to_digit_not_replaced() {
        // "II2" is one token containing digits — not a standalone numeral.
        let sn = index_game_name("Halo II2");
        assert_eq!(sn.numbered, "");
    }

    #[test]
    fn unicode_roman_numeral_chars_normalised() {
        // U+2161 is "Ⅱ" (double-struck II), NFKC normalises it to "II"
        let sn = index_game_name("Game \u{2161}");
        assert_eq!(sn.literal, "game ii");
        assert_eq!(sn.numbered, "game 2");
    }

    #[test]
    fn roman_case_insensitive() {
        let sn = index_game_name("game iv");
        assert_eq!(sn.numbered, "game 4");
    }

    #[test]
    fn roman_m_becomes_1000() {
        let sn = index_game_name("Game M");
        assert_eq!(sn.numbered, "game 1000");
    }

    // ── roman_to_arabic ──────────────────────────────────────────────────────

    #[test]
    fn roman_values_basic() {
        assert_eq!(roman_to_arabic("I"), 1);
        assert_eq!(roman_to_arabic("V"), 5);
        assert_eq!(roman_to_arabic("X"), 10);
        assert_eq!(roman_to_arabic("L"), 50);
        assert_eq!(roman_to_arabic("C"), 100);
        assert_eq!(roman_to_arabic("D"), 500);
        assert_eq!(roman_to_arabic("M"), 1000);
    }

    #[test]
    fn roman_subtractive() {
        assert_eq!(roman_to_arabic("IV"), 4);
        assert_eq!(roman_to_arabic("IX"), 9);
        assert_eq!(roman_to_arabic("XIV"), 14);
        assert_eq!(roman_to_arabic("XL"), 40);
        assert_eq!(roman_to_arabic("XC"), 90);
        assert_eq!(roman_to_arabic("CD"), 400);
        assert_eq!(roman_to_arabic("CM"), 900);
    }

    #[test]
    fn roman_composite() {
        assert_eq!(roman_to_arabic("VIII"), 8);
        assert_eq!(roman_to_arabic("XLII"), 42);
        assert_eq!(roman_to_arabic("MCMXCIX"), 1999);
        assert_eq!(roman_to_arabic("MMM"), 3000);
    }

    // ── create_matcher ───────────────────────────────────────────────────────

    #[test]
    fn empty_filter_matches_everything() {
        let m = create_matcher("");
        assert!(m(&index_game_name("Anything Goes")));
        assert!(m(&index_game_name("")));
    }

    #[test]
    fn whitespace_only_filter_matches_everything() {
        let m = create_matcher("   ");
        assert!(m(&index_game_name("Portal")));
    }

    #[test]
    fn literal_match() {
        let m = create_matcher("portal");
        assert!(m(&index_game_name("Portal")));
        assert!(!m(&index_game_name("Half-Life")));
    }

    #[test]
    fn arabic_digit_matches_roman_numbered_variant() {
        // User types "2", game is titled "Portal II" → should match via numbered
        let m = create_matcher("2");
        assert!(m(&index_game_name("Portal II")));
    }

    #[test]
    fn digit_boundary_no_false_positive() {
        // Searching "2" must NOT match "Portal 12"
        // "Portal 12" has no Roman numerals so numbered is empty — no match via numbered.
        let m = create_matcher("2");
        let sn = index_game_name("Portal 12");
        assert_eq!(sn.numbered, "", "no Roman numerals in 'Portal 12'");
        assert!(!m(&sn));
    }

    #[test]
    fn digit_boundary_via_numbered() {
        // "Game XII" → numbered = "game 12"
        // Searching "12" should match (12 in "game 12" with no adjacent digit).
        let m = create_matcher("12");
        assert!(m(&index_game_name("Game XII")));
    }

    #[test]
    fn digit_boundary_no_match_inside_larger_number() {
        // "Game CXII" → numbered = "game 112"
        // Searching "12" should NOT match because 12 is adjacent to 1 in "112".
        let m = create_matcher("12");
        let sn = index_game_name("Game CXII"); // 112
        assert_eq!(sn.numbered, "game 112");
        assert!(!m(&sn));
    }

    #[test]
    fn filter_with_text_and_digit() {
        // "portal 2" should match "Portal II" via numbered = "portal 2"
        let m = create_matcher("portal 2");
        assert!(m(&index_game_name("Portal II")));
    }

    #[test]
    fn filter_case_insensitive() {
        let m = create_matcher("PORTAL");
        assert!(m(&index_game_name("Portal")));
    }

    // ── Property 1: search round-trip ────────────────────────────────────────
    // A game's own name always matches a search for that name.

    #[test]
    fn round_trip_own_name_always_matches() {
        for name in [
            "Halo 3",
            "Call of Duty: Warzone",
            "FIFA 23",
            "DOOM",
            "Elden Ring",
        ] {
            let m = create_matcher(&name.to_lowercase());
            assert!(
                m(&index_game_name(name)),
                "searching a game's own name must match it: {name}"
            );
        }
    }

    // ── Property 2: Roman numeral normalisation is idempotent on Arabic numbers ─

    #[test]
    fn arabic_only_names_have_empty_numbered() {
        for name in ["Halo 3", "F1 23", "FIFA 23", "Need for Speed"] {
            let sn = index_game_name(name);
            assert_eq!(
                sn.numbered,
                "",
                "names with only Arabic digits must not change: {name}"
            );
        }
    }

    // ── Exact Roman → Arabic conversions ──────────────────────────────────────

    #[test]
    fn roman_titles_convert_to_expected_numbered_substrings() {
        let cases = [
            ("Halo II", "halo 2"),
            ("Halo XIV", "halo 14"),
            ("Final Fantasy XVI", "final fantasy 16"),
            ("Resident Evil IV", "resident evil 4"),
            ("Street Fighter V", "street fighter 5"),
            ("Diablo IV", "diablo 4"),
        ];
        for (name, expected) in cases {
            let sn = index_game_name(name);
            assert!(
                sn.numbered.contains(expected),
                "numbered form of {name:?} should contain {expected:?}, got {:?}",
                sn.numbered
            );
        }
    }

    // ── Digit-boundary matching ──────────────────────────────────────────────

    #[test]
    fn empty_filter_matches_anything() {
        assert!(create_matcher("")(&index_game_name("Anything")));
    }

    #[test]
    fn digit_boundary_two_does_not_match_halo_12() {
        assert!(!create_matcher("2")(&index_game_name("Halo 12")));
    }

    #[test]
    fn digit_boundary_two_matches_halo_ii() {
        assert!(create_matcher("2")(&index_game_name("Halo II")));
    }

    #[test]
    fn digit_boundary_twelve_matches_halo_12() {
        assert!(create_matcher("12")(&index_game_name("Halo 12")));
    }
}
