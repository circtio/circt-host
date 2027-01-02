//! Ordered typed hardware construction for Rust and foreign frontends.
//! The result is canonical FIRRTL source with all annotations and the checked
//! latch policy needed to replay a design.
mod common;
mod typed;

pub use typed::*;

pub type Id = usize;
pub type Origin = (String, u32);
/// The pinned MLIR IntegerType::kMaxWidth for a single hardware integer.
pub const MAX_WIDTH: u32 = (1 << 24) - 1;

#[derive(Debug, serde::Serialize)]
pub struct Emission {
    pub firrtl: String,
    pub latches: Vec<String>,
    pub files: Vec<String>,
}
