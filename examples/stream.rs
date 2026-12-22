//! cargo run --example stream -- [port]

use biolistener::prelude::*;

fn main() -> biolistener::Result<()> {
    let ip_port = std::env::args()
        .nth(1)
        .and_then(|p| p.parse().ok())
        .unwrap_or(12345);
    let mut board = BioListener::new(InputParams {
        ip_port,
        timeout: 30,
        ..Default::default()
    });
    board.prepare_session()?;
    println!("board connected on port {:?}", board.control_port());
    board.start_stream(DEFAULT_BUFFER_SIZE, "")?;
    std::thread::sleep(std::time::Duration::from_secs(5));
    board.stop_stream()?;
    for preset in [Preset::Default, Preset::Auxiliary] {
        let d = board.descr(preset).expect("preset");
        let data = board.get_board_data(None, preset)?;
        println!("{preset:?}: {} samples", data[d.timestamp_channel].len());
    }
    board.release_session()
}
