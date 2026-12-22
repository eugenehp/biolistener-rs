//! The BioListener driver.
//!
//! BioListener connects to *this host*: the driver listens on
//! `params.ip_port` (trying the next port, up to 200 of them, while one is
//! taken), waits up to `params.timeout` seconds for the board to connect,
//! resets its ADC, and from then on the one TCP connection carries both
//! commands (newline-terminated JSON, host → board) and data (44-byte packed
//! packets, board → host):
//!
//! | Field | Bytes |
//! |---|---|
//! | header `0xA0` | 1 |
//! | `ts`, ms, little-endian `u32` | 4 |
//! | `type`: 1 biosignals, 2 IMU | 1 |
//! | `n`, packet number, `u32` | 4 |
//! | `s_id`: ADC, 0 ADS131M08, 1 AD7771 | 1 |
//! | 8 × `u32` data | 32 |
//! | footer `0xC0` | 1 |

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::core::{timestamp, Board, Buffers, Error, InputParams, Result};
use crate::descr::{self, BoardDescr, Preset};

pub const DATA_CHANNELS: usize = 8;
pub const PACKET_HEADER: u8 = 0xA0;
pub const PACKET_FOOTER: u8 = 0xC0;
pub const PACKET_SIZE: usize = 1 + 4 + 1 + 4 + 1 + 4 * DATA_CHANNELS + 1;

pub const PACKET_DEBUG: u8 = 0;
pub const PACKET_BIOSIGNALS: u8 = 1;
pub const PACKET_IMU: u8 = 2;

pub const ADC_ADS131M08: u8 = 0;
pub const ADC_AD7771: u8 = 1;

pub const DEFAULT_PGA_GAIN: f64 = 8.0;
pub const DEFAULT_PORT: i32 = 12345;
const MAX_PORTS_TO_TRY: i32 = 200;
const SLEEP_BETWEEN_TRIES: Duration = Duration::from_millis(300);

/// Board commands (`BIOLISTENER_COMMAND_*`).
pub mod command {
    pub const SET_ADC_DATA_RATE: i64 = 1;
    pub const SET_ADC_CHANNEL_ENABLE: i64 = 2;
    pub const SET_ADC_CHANNEL_PGA: i64 = 3;
    pub const RESET_ADC: i64 = 4;
    pub const START_SAMPLING: i64 = 5;
    pub const STOP_SAMPLING: i64 = 6;
}

/// One packet off the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DataPacket {
    pub ts: u32,
    pub kind: u8,
    pub n: u32,
    pub s_id: u8,
    pub data: [u32; DATA_CHANNELS],
}

impl DataPacket {
    /// Parses a packet; `None` for a wrong length, header or footer.
    pub fn parse(b: &[u8]) -> Option<Self> {
        if b.len() != PACKET_SIZE || b[0] != PACKET_HEADER || b[PACKET_SIZE - 1] != PACKET_FOOTER {
            return None;
        }
        let u32_at = |o: usize| u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
        let mut data = [0u32; DATA_CHANNELS];
        for (i, d) in data.iter_mut().enumerate() {
            *d = u32_at(11 + 4 * i);
        }
        Some(Self {
            ts: u32_at(1),
            kind: b[5],
            n: u32_at(6),
            s_id: b[10],
            data,
        })
    }
}

/// Raw two's-complement ADC code to the unit of `reference` (µV for a µV
/// reference).
pub fn data_to_volts(reference: f64, raw_code: u32, pga_gain: f64, adc_resolution: f64) -> f64 {
    let resolution = reference / (adc_resolution * pga_gain);
    if raw_code <= 0x7F_FFFF {
        resolution * f64::from(raw_code)
    } else {
        resolution * f64::from(raw_code) - reference / pga_gain
    }
}

/// A biosignal sample in µV, for the packet's ADC.
pub fn channel_microvolts(s_id: u8, raw: u32, pga_gain: f64) -> Option<f64> {
    const ADC_RESOLUTION: f64 = 16_777_216.0;
    let reference = match s_id {
        ADC_AD7771 => 2_500_000.0,
        ADC_ADS131M08 => 1_200_000.0,
        _ => return None,
    };
    Some(data_to_volts(reference, raw, pga_gain, ADC_RESOLUTION) * 2.0)
}

/// `{"command":N}` and the newline that ends every command.
pub fn command_message(command: i64) -> String {
    format!("{{\"command\":{command}}}\n")
}

/// The gain a command sets, if it is `SET_ADC_CHANNEL_PGA` for a valid
/// channel: `(channel, pga)`.
fn parse_pga(msg: &str) -> Result<Option<(usize, f64)>> {
    let j: serde_json::Value = serde_json::from_str(msg.trim_end_matches('\n'))
        .map_err(|e| Error::InvalidArguments(format!("Failed to parse json: {e}")))?;
    if j.get("command").and_then(|c| c.as_i64()) != Some(command::SET_ADC_CHANNEL_PGA) {
        return Ok(None);
    }
    let channel = j
        .get("channel")
        .and_then(|c| c.as_i64())
        .ok_or_else(|| Error::InvalidArguments("Failed to parse json: no channel".into()))?;
    let pga = j
        .get("pga")
        .and_then(|p| p.as_f64())
        .ok_or_else(|| Error::InvalidArguments("Failed to parse json: no pga".into()))?;
    Ok((0..DATA_CHANNELS as i64)
        .contains(&channel)
        .then_some((channel as usize, pga)))
}

/// Gain sanity, checked once on the first packet: only
/// logged.
fn check_gains(s_id: u8, gains: &[f64; DATA_CHANNELS]) {
    for &g in gains {
        let bad = match s_id {
            ADC_AD7771 => !(1.0..=8.0).contains(&g),
            ADC_ADS131M08 => !(1.0..=128.0).contains(&g),
            _ => false,
        };
        if bad {
            log::error!("Invalid pga gain for ADC {s_id}: {g}");
            break;
        }
    }
}

/// Turns packets into rows of the default (biosignals) or auxiliary (IMU)
/// preset, with timestamps anchored to the board's clock on the first packet.
#[derive(Debug)]
pub struct Decoder {
    gains: Arc<Mutex<[f64; DATA_CHANNELS]>>,
    timestamp_offset: Option<f64>,
    last_n: [Option<u32>; 2],
}

impl Decoder {
    pub fn new(gains: Arc<Mutex<[f64; DATA_CHANNELS]>>) -> Self {
        Self {
            gains,
            timestamp_offset: None,
            last_n: [None; 2],
        }
    }

    /// The row and its preset, `Err(())` when the ADC is unknown (reading
    /// stops then), `Ok(None)` for packets that carry no row.
    #[allow(clippy::result_unit_err)]
    pub fn decode(
        &mut self,
        p: &DataPacket,
        now: f64,
        default: &BoardDescr,
        aux: &BoardDescr,
    ) -> std::result::Result<Option<(Preset, Vec<f64>)>, ()> {
        let gains = *self.gains.lock().expect("gains lock");
        let offset = *self.timestamp_offset.get_or_insert_with(|| {
            check_gains(p.s_id, &gains);
            now - f64::from(p.ts) / 1000.0
        });
        let ts = offset + f64::from(p.ts) / 1000.0;
        let (slot, preset, d) = match p.kind {
            PACKET_BIOSIGNALS => (0, Preset::Default, default),
            PACKET_IMU => (1, Preset::Auxiliary, aux),
            other => {
                log::error!("Unknown data packet type: {other}");
                return Ok(None);
            }
        };
        if let Some(last) = self.last_n[slot] {
            if last.wrapping_add(1) != p.n {
                log::error!(
                    "Package num mismatch, type {}: lost {} packets",
                    p.kind,
                    p.n.wrapping_sub(last).wrapping_sub(1)
                );
            }
        }
        self.last_n[slot] = Some(p.n);

        let mut row = vec![0.0; d.num_rows];
        row[d.timestamp_channel] = ts;
        row[d.package_num_channel.expect("package_num_channel")] = f64::from(p.n);
        if p.kind == PACKET_BIOSIGNALS {
            for (i, &ch) in d.eeg_channels.iter().enumerate().take(DATA_CHANNELS) {
                row[ch] = match channel_microvolts(p.s_id, p.data[i], gains[i]) {
                    Some(v) => v,
                    None => {
                        log::error!("Unknown sensor id: {}", p.s_id);
                        return Err(());
                    }
                };
            }
        } else {
            let f = |i: usize| f64::from(f32::from_bits(p.data[i]));
            for i in 0..3 {
                row[d.accel_channels[i]] = f(i);
                row[d.gyro_channels[i]] = f(i + 3);
            }
            row[d.temperature_channels[0]] = f(6);
            row[d.battery_channel.expect("battery_channel")] = f(7);
        }
        Ok(Some((preset, row)))
    }
}

/// A BioListener. `params.ip_address` is the address to listen on (all
/// interfaces when empty), `params.ip_port` the first port to try (12345 by
/// default), `params.timeout` how long to wait for the board, in seconds
/// (at least 3; lower values become 3).
pub struct BioListener {
    params: InputParams,
    buffers: Buffers,
    connection: Option<TcpStream>,
    control_port: Option<u16>,
    gains: Arc<Mutex<[f64; DATA_CHANNELS]>>,
    keep_alive: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl BioListener {
    pub fn new(params: InputParams) -> Self {
        Self {
            params,
            buffers: Buffers::new(descr::BIOLISTENER),
            connection: None,
            control_port: None,
            gains: Arc::new(Mutex::new([DEFAULT_PGA_GAIN; DATA_CHANNELS])),
            keep_alive: Arc::new(AtomicBool::new(false)),
            thread: None,
        }
    }

    /// The port the board connected to, once prepared.
    pub fn control_port(&self) -> Option<u16> {
        self.control_port
    }

    /// The per-channel PGA gains the µV conversion uses.
    pub fn channel_gains(&self) -> [f64; DATA_CHANNELS] {
        *self.gains.lock().expect("gains lock")
    }

    fn send_control_msg(&mut self, msg: &str) -> Result<()> {
        let stream = self
            .connection
            .as_mut()
            .ok_or(Error::General("ports for control are not set".into()))?;
        if let Some((channel, pga)) = parse_pga(msg)? {
            self.gains.lock().expect("gains lock")[channel] = pga;
            log::info!("Set gain for channel {channel}: {pga}");
        }
        stream
            .write_all(msg.as_bytes())
            .map_err(|e| Error::General(format!("failed to send control msg {msg}: {e}")))?;
        log::info!("Message: {msg} sent");
        Ok(())
    }

    fn listen(&mut self) -> Result<TcpListener> {
        let ip = self.params.ip_address.clone();
        log::info!("local ip addr is {ip}");
        for i in 0..MAX_PORTS_TO_TRY {
            let port = self.params.ip_port + i;
            let Ok(port16) = u16::try_from(port) else {
                break;
            };
            match TcpListener::bind((ip.as_str(), port16)) {
                Ok(l) => {
                    log::info!("use port {port} for control");
                    self.control_port = Some(port16);
                    return Ok(l);
                }
                Err(_) => log::warn!("failed to connect to {port}"),
            }
        }
        Err(Error::BoardNotReady("no free port to listen on".into()))
    }

    fn wait_for_connection(&self, listener: &TcpListener) -> Result<TcpStream> {
        listener
            .set_nonblocking(true)
            .map_err(|e| Error::General(e.to_string()))?;
        let attempts = (self.params.timeout as u64 * 1000) / SLEEP_BETWEEN_TRIES.as_millis() as u64;
        for i in 0..attempts.max(1) {
            log::trace!("waiting for accept {i}/{attempts}");
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).ok();
                    stream.set_read_timeout(Some(Duration::from_secs(3))).ok();
                    stream.set_write_timeout(Some(Duration::from_secs(3))).ok();
                    log::trace!("BioListener connected");
                    return Ok(stream);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(SLEEP_BETWEEN_TRIES)
                }
                Err(e) => return Err(Error::General(format!("error in accept: {e}"))),
            }
        }
        Err(Error::BoardNotReady(
            "BioListener - failed to establish connection".into(),
        ))
    }
}

impl Board for BioListener {
    fn board_id(&self) -> i32 {
        descr::BIOLISTENER_ID
    }

    fn buffers(&self) -> &Buffers {
        &self.buffers
    }

    fn is_prepared(&self) -> bool {
        self.connection.is_some()
    }

    fn prepare_session(&mut self) -> Result<()> {
        if self.is_prepared() {
            log::info!("Session is already prepared");
            return Ok(());
        }
        if self.params.timeout < 2 {
            self.params.timeout = 3;
            log::warn!("Timeout is too low, setting to 3 sec");
        }
        if self.params.ip_address.is_empty() {
            self.params.ip_address = "0.0.0.0".into();
            log::warn!("IP address is not set, listening on all network interfaces");
        }
        if self.params.ip_port <= 0 {
            self.params.ip_port = DEFAULT_PORT;
            log::warn!("IP port is not set, using default value {DEFAULT_PORT}");
        }
        let listener = self.listen()?;
        let stream = self.wait_for_connection(&listener)?;
        self.connection = Some(stream);
        if let Err(e) = self.send_control_msg(&command_message(command::RESET_ADC)) {
            self.connection = None;
            return Err(e);
        }
        std::thread::sleep(Duration::from_millis(500));
        Ok(())
    }

    fn start_stream(&mut self, buffer_size: usize, streamer_params: &str) -> Result<()> {
        if !self.is_prepared() {
            return Err(Error::BoardNotCreated);
        }
        if self.keep_alive.load(Ordering::SeqCst) {
            return Err(Error::StreamAlreadyRunning);
        }
        self.buffers.prepare(buffer_size, streamer_params)?;
        // Reading starts only if the command went out; success is reported
        // either way.
        if self
            .send_control_msg(&command_message(command::START_SAMPLING))
            .is_err()
        {
            return Ok(());
        }
        let mut stream = self
            .connection
            .as_ref()
            .and_then(|c| c.try_clone().ok())
            .ok_or_else(|| Error::General("cannot read the connection".into()))?;
        self.keep_alive.store(true, Ordering::SeqCst);
        let keep_alive = Arc::clone(&self.keep_alive);
        let buffers = self.buffers.clone();
        let default = self.buffers.descr(Preset::Default).expect("default preset");
        let aux = self
            .buffers
            .descr(Preset::Auxiliary)
            .expect("auxiliary preset");
        let mut decoder = Decoder::new(Arc::clone(&self.gains));
        self.thread = Some(std::thread::spawn(move || {
            let mut pending = Vec::new();
            let mut chunk = [0u8; PACKET_SIZE];
            while keep_alive.load(Ordering::SeqCst) {
                let n = match stream.read(&mut chunk) {
                    Ok(n) if n > 0 => n,
                    _ => {
                        log::trace!("no data received");
                        continue;
                    }
                };
                pending.extend_from_slice(&chunk[..n]);
                while pending.len() >= PACKET_SIZE {
                    let raw: Vec<u8> = pending.drain(..PACKET_SIZE).collect();
                    let Some(packet) = DataPacket::parse(&raw) else {
                        log::error!("Failed to parse data packet");
                        continue;
                    };
                    match decoder.decode(&packet, timestamp(), default, aux) {
                        Ok(Some((preset, mut row))) => buffers.push_package(&mut row, preset),
                        Ok(None) => {}
                        Err(()) => return,
                    }
                }
            }
        }));
        Ok(())
    }

    fn stop_stream(&mut self) -> Result<()> {
        if !self.keep_alive.load(Ordering::SeqCst) {
            return Err(Error::StreamThreadNotRunning);
        }
        if self
            .send_control_msg(&command_message(command::STOP_SAMPLING))
            .is_err()
        {
            log::warn!("failed to stop stream");
        }
        self.keep_alive.store(false, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        Ok(())
    }

    fn release_session(&mut self) -> Result<()> {
        if self.is_prepared() {
            if self.keep_alive.load(Ordering::SeqCst) {
                let _ = self.stop_stream();
            }
            self.buffers.free();
            self.connection = None;
            self.control_port = None;
        }
        Ok(())
    }

    /// Sends `config` as is; it has to be JSON, e.g.
    /// `{"command":3,"channel":0,"pga":4}` (which also updates the gain the
    /// µV conversion uses). Add the trailing newline yourself.
    fn config_board(&mut self, config: &str) -> Result<String> {
        self.send_control_msg(config)?;
        Ok(String::new())
    }
}

impl Drop for BioListener {
    fn drop(&mut self) {
        let _ = self.release_session();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(kind: u8, n: u32, s_id: u8, data: [u32; 8]) -> Vec<u8> {
        let mut b = vec![PACKET_HEADER];
        b.extend_from_slice(&1500u32.to_le_bytes());
        b.push(kind);
        b.extend_from_slice(&n.to_le_bytes());
        b.push(s_id);
        for d in data {
            b.extend_from_slice(&d.to_le_bytes());
        }
        b.push(PACKET_FOOTER);
        b
    }

    #[test]
    fn packet_is_44_bytes_and_parses() {
        assert_eq!(PACKET_SIZE, 44);
        let p = DataPacket::parse(&raw(1, 7, 0, [1, 2, 3, 4, 5, 6, 7, 8])).unwrap();
        assert_eq!((p.ts, p.kind, p.n, p.s_id, p.data[7]), (1500, 1, 7, 0, 8));
        let mut bad = raw(1, 7, 0, [0; 8]);
        bad[43] = 0;
        assert!(DataPacket::parse(&bad).is_none());
    }

    #[test]
    fn volts() {
        let r = 1_200_000.0 / (16_777_216.0 * 8.0);
        assert_eq!(data_to_volts(1_200_000.0, 1, 8.0, 16_777_216.0), r);
        assert_eq!(
            data_to_volts(1_200_000.0, 0xFF_FFFF, 8.0, 16_777_216.0),
            r * 16_777_215.0 - 150_000.0
        );
        assert_eq!(
            channel_microvolts(ADC_AD7771, 2, 1.0),
            Some(2_500_000.0 / 16_777_216.0 * 2.0 * 2.0)
        );
        assert_eq!(channel_microvolts(9, 2, 1.0), None);
    }

    #[test]
    fn rows_land_in_their_presets() {
        let default = &descr::BIOLISTENER[0].1;
        let aux = &descr::BIOLISTENER[1].1;
        let gains = Arc::new(Mutex::new([DEFAULT_PGA_GAIN; 8]));
        let mut dec = Decoder::new(gains);
        let p = DataPacket::parse(&raw(1, 1, ADC_ADS131M08, [1; 8])).unwrap();
        let (preset, row) = dec.decode(&p, 100.0, default, aux).unwrap().unwrap();
        assert_eq!(preset, Preset::Default);
        assert_eq!(row[11], 100.0);
        assert_eq!(row[0], 1.0);
        assert_eq!(row[1], channel_microvolts(ADC_ADS131M08, 1, 8.0).unwrap());

        let imu = [1.5f32, 2.5, 3.5, 4.5, 5.5, 6.5, 36.6, 87.0].map(f32::to_bits);
        let p = DataPacket::parse(&raw(2, 1, ADC_ADS131M08, imu)).unwrap();
        let (preset, row) = dec.decode(&p, 200.0, default, aux).unwrap().unwrap();
        assert_eq!(preset, Preset::Auxiliary);
        assert_eq!(row[11], 100.0, "timestamp anchored on the first packet");
        assert_eq!(
            &row[1..9],
            &[1.5, 2.5, 3.5, 4.5, 5.5, 6.5, f64::from(36.6f32), 87.0]
        );
    }

    #[test]
    fn unknown_adc_stops() {
        let d = &descr::BIOLISTENER[0].1;
        let a = &descr::BIOLISTENER[1].1;
        let mut dec = Decoder::new(Arc::new(Mutex::new([8.0; 8])));
        let p = DataPacket::parse(&raw(1, 1, 5, [0; 8])).unwrap();
        assert!(dec.decode(&p, 0.0, d, a).is_err());
    }

    #[test]
    fn commands() {
        assert_eq!(
            command_message(command::START_SAMPLING),
            "{\"command\":5}\n"
        );
        assert_eq!(
            parse_pga("{\"command\":3,\"channel\":2,\"pga\":4}\n").unwrap(),
            Some((2, 4.0))
        );
        assert_eq!(
            parse_pga("{\"command\":3,\"channel\":9,\"pga\":4}").unwrap(),
            None
        );
        assert_eq!(parse_pga("{\"command\":5}").unwrap(), None);
        assert!(parse_pga("not json").is_err());
    }
}
