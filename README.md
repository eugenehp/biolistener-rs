# biolistener

Rust driver for the **BioListener** 8-channel biosignal board over TCP
(board id 64): this host
listens (from `ip_port`, 12345 by default, trying up to 200 ports), the board
connects, `{"command":4}` resets the ADC, `5` / `6` start and stop sampling,
and 44-byte packets are converted to µV with the same ADS131M08 (1.2 V) /
AD7771 (2.5 V) references and per-channel PGA gains. `config_board` takes the
board's JSON commands; a `{"command":3,"channel":c,"pga":g}` also updates the
gain the conversion uses.

```rust
use biolistener::prelude::*;

fn main() -> biolistener::Result<()> {
    // Listens on all interfaces, port 12345, and waits for the board to connect.
    let mut board = BioListener::new(InputParams { timeout: 10, ..Default::default() });
    board.prepare_session()?;
    board.start_stream(DEFAULT_BUFFER_SIZE, "")?;
    std::thread::sleep(std::time::Duration::from_secs(1));
    let eeg = board.get_board_data(None, Preset::Default)?;
    let imu = board.get_board_data(None, Preset::Auxiliary)?;
    board.release_session()?;
    Ok(())
}
```

The API is one `Board` trait: `prepare_session`, `start_stream`,
`get_board_data` / `get_current_board_data`, `insert_marker`, `stop_stream`,
`release_session`. Data comes back as one `Vec<f64>` per row of the board
descriptor (`descr`).

Streamers: pass `file://<path>:w`,
`streaming_board://<multicast ip>:<port>` or `plotjuggler_udp://<ip>:<port>` to
`start_stream`, or add and remove them with `add_streamer` / `delete_streamer`.

With the `rlsl-013` feature, `lsl://<name>:<group>` streams a preset to a Lab
Streaming Layer outlet (through [`rlsl`](https://crates.io/crates/rlsl), re-exported
as `biolistener::rlsl`). `rlsl` is GPL-3.0, so a build with that feature is GPL-3.0.

MIT licensed.
