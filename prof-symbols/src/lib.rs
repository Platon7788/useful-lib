#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod backend;
mod cache;
mod config;
mod demangle;
mod error;
mod frame;
mod locate;
mod names;
#[cfg(feature = "symbol-server")]
mod server;
mod service;
mod symbolizer;

pub use backend::SymbolSource;
pub use cache::Resolution;
pub use config::{DEFAULT_CACHE_BYTES, SymbolConfig};
pub use demangle::demangle;
pub use error::{ErrorKind, SymbolError};
pub use frame::{Frame, InlineFrame, InlineLabel, LabelStyle, ModuleInfo, Precision, file_name};
pub use names::{
    CaptureSymbols, ServiceNames, StackEntry, capture_modules, preload_capture, resolve_callstack,
};
pub use service::{
    AddressKind, Lookup, Priority, ReadyEvent, RequestId, ServiceStats, SymbolService,
};
pub use symbolizer::{ModuleState, ModuleStatus, SymbolStats, Symbolizer};
