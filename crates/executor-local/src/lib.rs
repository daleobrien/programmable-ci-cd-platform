//! Runs a pipeline's jobs on this machine.
//!
//! Each job gets a workspace and a home folder of its own, so it finds only
//! what it declares, as it would on a fresh machine. That is to catch
//! mistakes: nothing stops a command from reading the rest of the disk.
//!
//! Everything is kept in one folder per pipeline:
//!
//! ```text
//! lock                           held while a run is going
//! sources/<source>               as they were when the run started
//! jobs/<job>/workspace, home, tmp
//! jobs/<job>/outputs/<output>/<its own name>
//! jobs/<job>/log
//! caches/<job>/<cache>           kept for the next run, with the times of the
//!                                inputs it was built from
//! ```
//!
//! A job's folders are in the same place every time, because Cargo and other
//! tools build again when paths change.

pub mod archive;
mod files;
mod host;
mod job;
mod process;
mod run;
pub mod sources;
mod times;

pub use files::{copy_changing, remove};
pub use host::Host;
pub use process::Stop;
pub use run::{
    Attempt, Bring, CHECKPOINT, Event, Finished, Outcome, Report, Settings, Single, output_path,
    run, state_folder,
};
pub use times::age;
