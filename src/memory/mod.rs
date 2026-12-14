//! Bellek ölçümü ve temizleme motoru.

mod clean;
mod ntapi;
mod region;
mod snapshot;

pub use clean::{CleanError, Report, Source, clean, prepare, running_processes};
pub use region::{Mask, Region};
pub use snapshot::Snapshot;
