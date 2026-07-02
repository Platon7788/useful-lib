//! Verbosity tier for educational tooltip text.
//!
//! Every catalogue entry across [`super::mnemonic`], [`super::idiom`],
//! [`super::compiler`], [`super::antidisasm`], [`super::boundary`], and
//! [`super::branch`] ships **three** strings per locale:
//!
//! - **Compact** — telegraphic, ≤ ~60 chars. Senior REs who already know
//!   the patterns just want a quick reminder ("TIB self-ptr (Win32)",
//!   "Anti-VM CPUID leaf 0x40000000").
//! - **Standard** — one or two sentences, ~120–240 chars. Default. What
//!   the catalogue shipped with through v0.11.x.
//! - **Educational** — three to five sentences with concrete context,
//!   examples, *why* the pattern exists, and what nearby code usually
//!   looks like. For learners reverse engineering as a learning
//!   exercise.
//!
//! Fallback rule: when a catalogue entry hasn't filled `Compact` or
//! `Educational` yet, the renderer transparently reuses `Standard`.
//! New content trickles in across releases; older entries don't block
//! the verbosity switch from working.

/// User-selectable verbosity for every educational tooltip line.
///
/// Hosts typically expose this through a config field (e.g. the UI
/// crate's `DisasmViewConfig::verbosity`) and pass the chosen value
/// into every `description_for` / `gotcha_for` call. Applies
/// uniformly to mnemonic / idiom / compiler-pattern / anti-disasm /
/// boundary / operand-hint / branch-direction lines so the analyst
/// gets a consistent reading experience.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum HintVerbosity {
    /// Telegraphic single-clause hint — for analysts who already know
    /// every pattern and want minimal screen real estate.
    Compact,
    /// One-to-two-sentence default. Matches the historical wording
    /// that shipped with the library.
    #[default]
    Standard,
    /// Three-to-five-sentence expanded explanation with context,
    /// examples, and *why* the pattern matters — pitched at learners
    /// using reverse engineering as an educational exercise.
    Educational,
}

/// Three-tier text payload. Empty `compact` / `educational` strings
/// transparently fall back to `standard` via [`pick`].
///
/// Keeps both locales side-by-side so a single `&'static HintTiers`
/// reference flows through the renderer without per-locale plumbing.
#[derive(Debug, Clone, Copy)]
pub struct HintTiers {
    /// Compact EN — `""` means "no compact form authored, use standard".
    pub compact_en: &'static str,
    /// Compact RU — `""` means "no compact form authored, use standard".
    pub compact_ru: &'static str,
    /// Educational EN — `""` means "no educational form authored, use standard".
    pub educational_en: &'static str,
    /// Educational RU — `""` means "no educational form authored, use standard".
    pub educational_ru: &'static str,
}

impl HintTiers {
    /// Empty tier set — every variant falls back to the entry's
    /// `Standard` strings. Used as the `..HintTiers::EMPTY` filler
    /// for catalogue entries that haven't been tier-expanded yet.
    pub const EMPTY: Self = Self {
        compact_en: "",
        compact_ru: "",
        educational_en: "",
        educational_ru: "",
    };
}

impl Default for HintTiers {
    fn default() -> Self {
        Self::EMPTY
    }
}

/// Pick the right tier with locale awareness and empty-string
/// fallback to the `Standard` strings (`std_en` / `std_ru`).
///
/// Centralised so every catalogue type uses the same fallback rule:
/// asking for `Compact` when the entry didn't author one returns
/// `Standard` rather than an empty line in the tooltip.
#[inline]
#[must_use]
pub fn pick(
    tiers: &HintTiers,
    std_en: &'static str,
    std_ru: &'static str,
    locale: crate::i18n::Locale,
    verbosity: HintVerbosity,
) -> &'static str {
    use crate::i18n::Locale::*;
    let pick = |tier: &'static str, fallback: &'static str| -> &'static str {
        if tier.is_empty() { fallback } else { tier }
    };
    match (verbosity, locale) {
        (HintVerbosity::Compact, En) => pick(tiers.compact_en, std_en),
        (HintVerbosity::Compact, Ru) => pick(tiers.compact_ru, std_ru),
        (HintVerbosity::Standard, En) => std_en,
        (HintVerbosity::Standard, Ru) => std_ru,
        (HintVerbosity::Educational, En) => pick(tiers.educational_en, std_en),
        (HintVerbosity::Educational, Ru) => pick(tiers.educational_ru, std_ru),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::Locale;

    #[test]
    fn default_verbosity_is_standard() {
        assert_eq!(HintVerbosity::default(), HintVerbosity::Standard);
    }

    #[test]
    fn empty_tier_falls_back_to_standard() {
        let std_en = "Standard EN";
        let std_ru = "Standard RU";
        let tiers = HintTiers::EMPTY;
        // Every (verbosity, locale) combination must return the
        // standard string when tiers are empty.
        for v in [
            HintVerbosity::Compact,
            HintVerbosity::Standard,
            HintVerbosity::Educational,
        ] {
            assert_eq!(pick(&tiers, std_en, std_ru, Locale::En, v), std_en);
            assert_eq!(pick(&tiers, std_en, std_ru, Locale::Ru, v), std_ru);
        }
    }

    #[test]
    fn populated_tier_is_returned() {
        let tiers = HintTiers {
            compact_en: "C-EN",
            compact_ru: "C-RU",
            educational_en: "E-EN",
            educational_ru: "E-RU",
        };
        assert_eq!(
            pick(
                &tiers,
                "STD-EN",
                "STD-RU",
                Locale::En,
                HintVerbosity::Compact
            ),
            "C-EN"
        );
        assert_eq!(
            pick(
                &tiers,
                "STD-EN",
                "STD-RU",
                Locale::Ru,
                HintVerbosity::Educational
            ),
            "E-RU"
        );
        // Standard tier always uses standard strings, regardless of
        // whether tiers populated compact/educational.
        assert_eq!(
            pick(
                &tiers,
                "STD-EN",
                "STD-RU",
                Locale::En,
                HintVerbosity::Standard
            ),
            "STD-EN"
        );
    }

    #[test]
    fn ron_round_trip_preserves_verbosity() {
        let v = HintVerbosity::Educational;
        let s = ron::ser::to_string(&v).unwrap();
        let restored: HintVerbosity = ron::from_str(&s).unwrap();
        assert_eq!(v, restored);
    }
}
