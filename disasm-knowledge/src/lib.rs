//! # disasm-knowledge
//!
//! Headless x86 / x86-64 disassembly knowledge — mnemonic explanations,
//! idiom / boundary / anti-disasm / compiler-pattern detectors, ABI
//! register-role tables, structured operand parser. Bi-locale (EN/RU)
//! catalogue with three verbosity tiers (Compact / Standard /
//! Educational).
//!
//! ## Layering
//!
//! This crate is the **knowledge** layer. It pairs with:
//!
//! * a **decoder** (e.g. [`iced-x86`], [`capstone`]) that turns raw
//!   bytes into mnemonic / operand strings — this crate does **not**
//!   decode; consumers feed it pre-decoded `&str` mnemonics
//! * an **applicator** — your tool: a UI widget, a CLI, an IDA
//!   plugin, an AI/MCP server. The applicator picks instructions to
//!   ask about, calls into the catalogues, and renders the result.
//!
//! ```text
//!     bytes ─► [decoder] ─► (mnemonic, operands) ─► [disasm-knowledge]
//!                                                          │
//!                                                          ▼
//!                                                "function prologue"
//!                                            "[rax+rbx*4]: array index"
//!                                              "rdtsc: anti-debug …"
//! ```
//!
//! ## Quick start
//!
//! ```rust
//! use disasm_knowledge::{mnemonic, Locale, HintVerbosity};
//!
//! if let Some(info) = mnemonic::lookup("xor") {
//!     let text = info.description_for(Locale::En, HintVerbosity::Compact);
//!     println!("xor → {text}");
//! }
//! ```
//!
//! ## What's in each module
//!
//! | Module              | Knowledge                                              |
//! |---------------------|--------------------------------------------------------|
//! | [`mnemonic`]        | Per-mnemonic explanations + anti-RE gotchas (~126)     |
//! | [`idiom`]           | Multi-instruction idioms (prologue, NULL-check, …)     |
//! | [`boundary`]        | Function / basic-block boundary recognition            |
//! | [`antidisasm`]      | Anti-disasm / anti-debug / VM-detection tricks         |
//! | [`compiler`]        | Compiler-specific patterns (vtable, SEH, IAT thunks…)  |
//! | [`abi`]             | Calling-convention register roles (Win64, SysV, …)     |
//! | [`operand`]         | Structured operand parser (memory / register / imm)    |
//! | [`branch`]          | Branch-direction classifier (forward / backward / self)|
//! | [`hint_verbosity`]  | Tier-selection helper for catalogue strings            |
//! | [`i18n`]            | [`Locale`] enum (EN / RU)                              |
//!
//! [`iced-x86`]: https://crates.io/crates/iced-x86
//! [`capstone`]: https://crates.io/crates/capstone

#![warn(missing_docs)]
#![warn(unreachable_pub)]
// `private_intra_doc_links` stays allow-ed because a few `Self::*`-style
// doc-links on private impl items would otherwise warn. Broken
// intra-doc-links are *not* allowed — the catalogue migration
// rewrote every cross-crate reference to either a local `crate::*`
// path or self-contained prose, so any future broken link is a
// regression worth flagging.
#![allow(rustdoc::private_intra_doc_links)]

pub mod abi;
pub mod antidisasm;
pub mod boundary;
pub mod branch;
pub mod compiler;
pub mod hint_verbosity;
pub mod i18n;
pub mod idiom;
pub mod mnemonic;
pub mod operand;

// Flat re-exports for the most common types — keeps the call sites
// terse (`disasm_knowledge::Locale`, not `disasm_knowledge::i18n::Locale`).
pub use hint_verbosity::{HintTiers, HintVerbosity};
pub use i18n::Locale;
