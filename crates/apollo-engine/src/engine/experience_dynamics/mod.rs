mod advice;
mod chain;
mod checkpoint;
mod memory;
mod registry;
mod types;

pub use chain::*;
pub(crate) use checkpoint::deserialize_optional_checkpoint;
pub use checkpoint::ExperienceCheckpoint;
pub use memory::*;
pub use registry::*;
pub use types::*;

pub const MAX_EXPERIENCE_SIGNALS: usize = 64;
pub const MAX_FRAME_SIGNALS: usize = 32;
pub const MAX_EXPERIENCE_COHORTS: usize = 64;
pub const MAX_EXPERIENCE_CELLS: usize = 1024;
pub const MAX_EXPERIENCE_STREAMS: usize = 128;
pub const EXPERIENCE_SCALE_NS: [u64; 3] = [250_000_000, 5_000_000_000, 120_000_000_000];
pub use advice::*;
