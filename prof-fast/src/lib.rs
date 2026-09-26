#![doc = include_str!("../README.md")]
#![deny(unsafe_op_in_unsafe_fn)]
#![warn(missing_docs)]

pub mod armed;
pub mod barrier;
pub mod lane;
pub mod raw;
pub mod ring;
pub mod sched;
pub mod sync;
pub mod tsc;

pub use lane::{Begin, BindError, Clock, LaneRef, State};
pub use ring::{Layout, LayoutError, Producer};
