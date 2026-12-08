#![recursion_limit = "256"] // the global-attribute json! in meta.rs has more than 60 entries

//! SnowMapPy core: gap-filling of daily MODIS NDSI snow cover.
//!
//! Output values are bit-identical to the reference implementation
//! (haytamelyo/SnowMapPy @ 5e13e83); `kernels` holds every rule that guarantees it.

pub mod kernels;
pub mod meta;
pub mod pipeline;
pub mod roi;
pub mod store;
pub mod time;

pub type Error = Box<dyn std::error::Error + Send + Sync>;
pub type Res<T> = Result<T, Error>;
