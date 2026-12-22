//! # biolistener
//!
//! A Rust driver for the **BioListener** 8-channel biosignal board (ADS131M08 or
//! AD7771 front end, plus an IMU) over TCP: the board connects to this host,
//! commands are JSON lines, data is 44-byte packets, and rows follow a fixed
//! layout (board id 64): biosignals in the default
//! preset, IMU / temperature / battery in the auxiliary one.
//!
//! The API is the [`core::Board`] trait:
//! `prepare_session`, `start_stream`, `get_board_data` /
//! `get_current_board_data`, `insert_marker`, `stop_stream`,
//! `release_session`. Data comes back as one `Vec<f64>` per row of the board
//! descriptor ([`descr`]).
//!
//! ```no_run
//! use biolistener::prelude::*;
//!
//! # fn main() -> biolistener::Result<()> {
//! // Listens on all interfaces, port 12345, and waits for the board to connect.
//! let mut board = BioListener::new(InputParams { timeout: 10, ..Default::default() });
//! board.prepare_session()?;
//! board.start_stream(DEFAULT_BUFFER_SIZE, "")?;
//! std::thread::sleep(std::time::Duration::from_secs(1));
//! let eeg = board.get_board_data(None, Preset::Default)?;
//! let imu = board.get_board_data(None, Preset::Auxiliary)?;
//! board.release_session()?;
//! # Ok(())
//! # }
//! ```

pub mod board;
pub mod core;
pub mod descr;
#[cfg(feature = "lsl")]
mod lsl;

pub use crate::core::{Error, Result};

/// The `rlsl` the LSL outlets are built on (feature `rlsl-013`). Use it from
/// here rather than depending on `rlsl` yourself, so both stay one version.
#[cfg(feature = "rlsl-013")]
pub use rlsl;

pub mod prelude {
    pub use crate::board::BioListener;
    pub use crate::core::{Board, InputParams, DEFAULT_BUFFER_SIZE};
    pub use crate::descr::{BoardDescr, Preset};
}
