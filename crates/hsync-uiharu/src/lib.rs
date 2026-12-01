//! The uiharu decode engine on HSync's captures.
//!
//! A capture's samples are fed into decode pipelines as they arrive ([`Feeder`] cuts the
//! bit-packed channels of a [`hsync_capture::LogicCapture`] into the engine's blocks), the
//! events every pipeline puts out are kept in a [`Store`] per stream, which answers the
//! interface's questions (lanes, rows, searches) in the capture's own sample positions through
//! the [`Decoder`], which runs all of it on a thread of its own so that decoding keeps up with
//! a capture in progress.

#![forbid(unsafe_code)]

mod feed;
mod filter;
mod query;
mod roles;
mod run;
mod search;
mod states;
mod store;

pub use feed::{FeedError, Feeder};
pub use filter::{EventFilter, FieldFilter, FieldOp, StreamSummary};
pub use query::{Hit, SettledWindow, StreamProgress};
pub use roles::{EventRole, RolePart};
pub use run::{DecodeError, Decoder, Position, Stream, Update, channels_read};
pub use search::Needle;
pub use store::{AnnotationLane, EventPage, EventRow, LaneBlock, Store, StreamView};
