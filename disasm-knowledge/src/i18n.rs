//! User-visible language enum for catalogue strings.
//!
//! This crate ships **two** strings per catalogue entry (EN + RU), each
//! optionally with Compact / Educational tier expansions on top of the
//! Standard wording (see [`crate::hint_verbosity`]). The downstream
//! UI / CLI / tool picks the appropriate variant via this enum.
//!
//! Intentionally minimal: no per-widget catalogue (those live in the
//! UI library) — just the discriminator the catalogue lookups need.
//! Consumers that already carry their own `Locale` type can implement
//! `From`/`Into` at their crate boundary.
//!
//! Russian (`Locale::Ru`) requires the host (if rendering) to bake
//! `GlyphRanges::Cyrillic` (or a superset) into the active font atlas
//! — otherwise non-ASCII characters render as `?` placeholders. This
//! crate itself never renders anything, so the requirement is purely
//! a downstream concern.

use serde::{Deserialize, Serialize};

/// User-visible language. Default English.
///
/// `serde` for round-trip in saved configs (so a host that persists
/// the chosen locale to disk keeps it across runs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Locale {
    /// English. The default — no extra glyph ranges required, every
    /// label fits in Basic Latin.
    #[default]
    En,
    /// Russian. Requires the host to bake `GlyphRanges::Cyrillic`
    /// (or a superset) into the active font atlas if rendered —
    /// otherwise non-ASCII characters render as `?` placeholders.
    Ru,
}

impl Locale {
    /// Short tag (`"en"` / `"ru"`) — useful for logs / debug overlays.
    pub fn tag(self) -> &'static str {
        match self {
            Locale::En => "en",
            Locale::Ru => "ru",
        }
    }
}
