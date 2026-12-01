use std::{
    io::{self, Read, Write},
    net::{Shutdown, TcpStream},
    sync::{
        Mutex,
        mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use snow::{Builder, TransportState};

use crate::audio::{self, DesktopMode, FRAME_BYTES, SYSTEM_FRAME_BYTES};
use crate::discovery::display_name;

const LEGACY_MAGIC: &[u8] = b"MICSHARE\x01";
const V2_MAGIC: &[u8] = b"MICSHARE\x02";
const MAGIC: &[u8] = b"MICSHARE\x03";
const CAPABILITY_ACK: u8 = 3;
// The v3 metadata record contains a big-endian port, a one-byte length and
// up to 63 ASCII display-name bytes. A zero port or an empty name means unknown.
const METADATA_BYTES: usize = 2 + 1 + 63;
const POLL: Duration = Duration::from_millis(100);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(8);
const CONSENT_TIMEOUT: Duration = Duration::from_secs(120);
const TAG_BYTES: usize = 16;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Control {
    Accept,
    Confirm {
        share_microphone: bool,
        desktop: DesktopMode,
    },
    Cancel,
}

#[derive(Debug)]
pub enum Event {
    Incoming,
    Verify(String),
    Paired {
        name: Option<String>,
        listen_port: Option<u16>,
    },
    Connected {
        sending: bool,
        desktop: DesktopMode,
    },
}

fn next_control(commands: &Receiver<Control>) -> Result<Option<Control>> {
    match commands.try_recv() {
        Ok(Control::Cancel) | Err(TryRecvError::Disconnected) => bail!("Connection cancelled"),
        Ok(command) => Ok(Some(command)),
        Err(TryRecvError::Empty) => Ok(None),
    }
}

// One socket read per poll so deadlines and Cancel still apply to partial records.
fn read_part(socket: &mut TcpStream, dest: &mut [u8]) -> Result<usize> {
    match socket.read(dest) {
        Ok(0) => Err(io::Error::new(io::ErrorKind::UnexpectedEof, "Peer disconnected").into()),
        Ok(count) => Ok(count),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
            ) =>
        {
            Ok(0)
        }
        Err(error) => Err(error.into()),
    }
}

fn read_until(
    socket: &mut TcpStream,
    mut dest: &mut [u8],
    deadline: Instant,
    commands: &Receiver<Control>,
) -> Result<()> {
    while !dest.is_empty() {
        ensure!(Instant::now() < deadline, "Peer did not respond in time");
        next_control(commands)?;
        let count = read_part(socket, dest)?;
        dest = &mut dest[count..];
    }
    Ok(())
}

fn wait_for_accept(socket: &mut TcpStream, commands: &Receiver<Control>) -> Result<()> {
    let deadline = Instant::now() + CONSENT_TIMEOUT;
    loop {
        ensure!(Instant::now() < deadline, "Connection request expired");
        if next_control(commands)? == Some(Control::Accept) {
            return Ok(());
        }
        ensure!(
            read_part(socket, &mut [0])? == 0,
            "Unexpected data before acceptance"
        );
    }
}

fn negotiated(local: DesktopMode, remote: DesktopMode) -> DesktopMode {
    match (local, remote) {
        (DesktopMode::Send, DesktopMode::Play) | (DesktopMode::Play, DesktopMode::Send) => local,
        _ => DesktopMode::Off,
    }
}

fn verify(
    socket: &mut TcpStream,
    crypto: &mut TransportState,
    commands: &Receiver<Control>,
    legacy: bool,
) -> Result<(bool, DesktopMode)> {
    let deadline = Instant::now() + CONSENT_TIMEOUT;
    let mut local_choice = None;
    let mut remote_choice = None;
    let mut record = [0; 1 + TAG_BYTES];
    let mut filled = 0;
    loop {
        ensure!(Instant::now() < deadline, "Pairing confirmation expired");
        if let Some(Control::Confirm {
            share_microphone,
            desktop,
        }) = next_control(commands)?
            && local_choice.is_none()
        {
            let mut confirmation = [0; 1 + TAG_BYTES];
            let desktop = if legacy { DesktopMode::Off } else { desktop };
            let choice = match desktop {
                DesktopMode::Off => 1,
                DesktopMode::Send => 2,
                DesktopMode::Play => 3,
            };
            crypto.write_message(&[choice], &mut confirmation)?;
            socket.write_all(&confirmation)?;
            local_choice = Some((share_microphone, desktop));
        }
        if remote_choice.is_none() {
            filled += read_part(socket, &mut record[filled..])?;
            if filled == record.len() {
                let mut answer = [0];
                crypto.read_message(&record, &mut answer)?;
                remote_choice = Some(match answer[0] {
                    1 => DesktopMode::Off,
                    2 if !legacy => DesktopMode::Send,
                    3 if !legacy => DesktopMode::Play,
                    _ => bail!("Invalid pairing confirmation"),
                });
            }
        }
        if let Some(remote) = remote_choice {
            if let Some((share_microphone, desktop)) = local_choice {
                return Ok((share_microphone, negotiated(desktop, remote)));
            }
            ensure!(
                read_part(socket, &mut [0])? == 0,
                "Unexpected audio before confirmation"
            );
        }
    }
}

fn socket_options(socket: &TcpStream) -> io::Result<()> {
    socket.set_nodelay(true)?;
    socket.set_read_timeout(Some(POLL))?;
    socket.set_write_timeout(Some(HANDSHAKE_TIMEOUT))
}

fn outgoing_hello(socket: &mut TcpStream, commands: &Receiver<Control>) -> Result<&'static [u8]> {
    let endpoint = socket.peer_addr()?;
    socket.write_all(MAGIC)?;
    let mut ack = [0];
    match read_until(
        socket,
        &mut ack,
        Instant::now() + HANDSHAKE_TIMEOUT,
        commands,
    ) {
        Ok(()) => {
            ensure!(
                ack == [CAPABILITY_ACK],
                "Peer declined or sent an incompatible greeting"
            );
            Ok(MAGIC)
        }
        // v2 closes as soon as it sees an unknown preamble, before it prompts.
        // Once a v3 peer has acknowledged the greeting, its decision is final.
        Err(error)
            if error.downcast_ref::<io::Error>().is_some_and(|io| {
                matches!(
                    io.kind(),
                    io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset
                )
            }) =>
        {
            // Let the v2 UI finish removing the previous session before reconnecting.
            thread::sleep(POLL);
            next_control(commands)?;
            let (send, connected) = mpsc::channel();
            thread::spawn(move || {
                let _ = send.send(TcpStream::connect_timeout(
                    &endpoint,
                    Duration::from_secs(4),
                ));
            });
            loop {
                next_control(commands)?;
                match connected.recv_timeout(POLL) {
                    Ok(result) => {
                        *socket = result.context("Reconnecting to a previous app version")?;
                        break;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => bail!("Reconnect worker stopped"),
                    Err(mpsc::RecvTimeoutError::Timeout) => (),
                }
            }
            socket_options(socket)?;
            next_control(commands)?;
            socket.write_all(V2_MAGIC)?;
            Ok(V2_MAGIC)
        }
        Err(error) => Err(error),
    }
}

fn metadata(port: u16, name: &str) -> [u8; METADATA_BYTES] {
    let mut payload = [0; METADATA_BYTES];
    payload[..2].copy_from_slice(&port.to_be_bytes());
    if let Some(name) = display_name(name) {
        payload[2] = name.len() as u8;
        payload[3..3 + name.len()].copy_from_slice(name.as_bytes());
    }
    payload
}

fn peer_metadata(payload: &[u8; METADATA_BYTES]) -> Result<Event> {
    let port = u16::from_be_bytes([payload[0], payload[1]]);
    let name = payload[3..]
        .get(..usize::from(payload[2]))
        .context("Invalid peer name length")?;
    let name = display_name(std::str::from_utf8(name).context("Invalid peer name encoding")?);
    Ok(Event::Paired {
        name,
        listen_port: (port != 0).then_some(port),
    })
}

fn pair(
    socket: &mut TcpStream,
    initiator: bool,
    listen_port: u16,
    local_name: &str,
    commands: &Receiver<Control>,
    emit: &mut impl FnMut(Event),
) -> Result<(TransportState, bool, DesktopMode)> {
    socket_options(socket)?;
    let magic = if initiator {
        let magic = outgoing_hello(socket, commands)?;
        let mut reply = [0];
        read_until(
            socket,
            &mut reply,
            Instant::now() + CONSENT_TIMEOUT,
            commands,
        )?;
        ensure!(reply == [1], "Peer declined the connection");
        magic
    } else {
        let mut header = [0; MAGIC.len()];
        read_until(
            socket,
            &mut header,
            Instant::now() + HANDSHAKE_TIMEOUT,
            commands,
        )?;
        let magic = if header == MAGIC {
            socket.write_all(&[CAPABILITY_ACK])?;
            MAGIC
        } else if header == V2_MAGIC {
            V2_MAGIC
        } else if header == LEGACY_MAGIC {
            LEGACY_MAGIC
        } else {
            bail!("Incompatible connection request. Update both apps to the same version.")
        };
        emit(Event::Incoming);
        if let Err(reason) = wait_for_accept(socket, commands) {
            let _ = socket.write_all(&[0]);
            return Err(reason);
        }
        socket.write_all(&[1])?;
        magic
    };

    // XX authenticates possession of fresh per-session keys. The users authenticate
    // the two machines by comparing the transcript over an independent channel.
    let builder = Builder::new("Noise_XX_25519_ChaChaPoly_BLAKE2s".parse()?).prologue(magic)?;
    let key = builder.generate_keypair()?;
    let builder = builder.local_private_key(&key.private)?;
    let mut handshake = if initiator {
        builder.build_initiator()?
    } else {
        builder.build_responder()?
    };
    let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    // XX has three fixed-length handshake messages with empty application payloads.
    let mut message = [0; 96];
    for size in [32, 96, 64] {
        if handshake.is_my_turn() {
            let count = handshake.write_message(&[], &mut message)?;
            ensure!(count == size, "Unexpected handshake length");
            socket.write_all(&message[..count])?;
        } else {
            read_until(socket, &mut message[..size], deadline, commands)?;
            handshake.read_message(&message[..size], &mut [])?;
        }
    }
    let code = handshake.get_handshake_hash()[..10]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|group| format!("{:04X}", u16::from_be_bytes(*group)))
        .collect::<Vec<_>>()
        .join(" ");
    let mut crypto = handshake.into_transport_mode()?;
    emit(Event::Verify(code));
    let (share_microphone, desktop) = verify(socket, &mut crypto, commands, magic == LEGACY_MAGIC)?;
    let peer = if magic == MAGIC {
        let mut payload = metadata(listen_port, local_name);
        let mut record = [0; METADATA_BYTES + TAG_BYTES];
        crypto.write_message(&payload, &mut record)?;
        socket.write_all(&record)?;
        read_until(
            socket,
            &mut record,
            Instant::now() + HANDSHAKE_TIMEOUT,
            commands,
        )?;
        crypto.read_message(&record, &mut payload)?;
        peer_metadata(&payload)?
    } else {
        Event::Paired {
            name: None,
            listen_port: None,
        }
    };
    emit(peer);
    Ok((crypto, share_microphone, desktop))
}

fn audio_socket_error(error: io::Error) -> anyhow::Error {
    use io::ErrorKind::{BrokenPipe, ConnectionAborted, ConnectionReset, UnexpectedEof};
    match error.kind() {
        BrokenPipe | ConnectionAborted | ConnectionReset | UnexpectedEof => {
            anyhow::anyhow!("The other device disconnected.")
        }
        _ => anyhow::Error::new(error).context("Audio connection interrupted"),
    }
}

// A record holds exactly 20 ms of mono PCM, optionally followed by 20 ms of stereo
// PCM. Only a negotiated desktop sender appends that field. Channel boundaries and
// record sizes are fixed for the session, and Noise authenticates the whole record.
const MAX_PCM: usize = FRAME_BYTES + SYSTEM_FRAME_BYTES;

fn write_record(socket: &mut TcpStream, crypto: &Mutex<TransportState>, pcm: &[u8]) -> Result<()> {
    let mut record = [0; MAX_PCM + TAG_BYTES];
    let size = crypto.lock().unwrap().write_message(pcm, &mut record)?;
    socket
        .write_all(&record[..size])
        .map_err(audio_socket_error)
}

fn read_record(
    socket: &mut TcpStream,
    crypto: &Mutex<TransportState>,
    pcm: &mut [u8],
) -> Result<()> {
    let mut record = [0; MAX_PCM + TAG_BYTES];
    let record = &mut record[..pcm.len() + TAG_BYTES];
    socket.read_exact(record).map_err(audio_socket_error)?;
    crypto.lock().unwrap().read_message(record, pcm)?;
    Ok(())
}

fn enqueue<const N: usize>(queue: &SyncSender<[u8; N]>, frame: [u8; N]) -> Result<()> {
    match queue.try_send(frame) {
        Ok(()) | Err(TrySendError::Full(_)) => Ok(()),
        Err(TrySendError::Disconnected(_)) => bail!("Audio worker stopped"),
    }
}

fn capture<const N: usize>(mut pipe: impl Read, queue: SyncSender<[u8; N]>) -> Result<()> {
    loop {
        let mut frame = [0; N];
        pipe.read_exact(&mut frame).context("Reading local audio")?;
        enqueue(&queue, frame)?;
    }
}

fn play<const N: usize>(mut pipe: impl Write, frames: Receiver<[u8; N]>) -> Result<()> {
    for frame in frames {
        pipe.write_all(&frame).context("Writing received audio")?;
    }
    Ok(())
}

fn send_audio(
    mut socket: TcpStream,
    crypto: &Mutex<TransportState>,
    mic: Receiver<[u8; FRAME_BYTES]>,
    system: Option<Receiver<[u8; SYSTEM_FRAME_BYTES]>>,
) -> Result<()> {
    let period = Duration::from_millis(20);
    let mut next = Instant::now();
    loop {
        thread::sleep(next.saturating_duration_since(Instant::now()));
        let mut pcm = [0; MAX_PCM];
        if let Ok(frame) = mic.try_recv() {
            pcm[..FRAME_BYTES].copy_from_slice(&frame);
        }
        let length = if let Some(system) = &system {
            if let Ok(frame) = system.try_recv() {
                pcm[FRAME_BYTES..].copy_from_slice(&frame);
            }
            MAX_PCM
        } else {
            FRAME_BYTES
        };
        write_record(&mut socket, crypto, &pcm[..length])?;
        next += period;
        if next < Instant::now() {
            next = Instant::now() + period;
        }
    }
}

fn receive_audio(
    mut socket: TcpStream,
    crypto: &Mutex<TransportState>,
    mic: SyncSender<[u8; FRAME_BYTES]>,
    system: Option<SyncSender<[u8; SYSTEM_FRAME_BYTES]>>,
) -> Result<()> {
    let length = if system.is_some() {
        MAX_PCM
    } else {
        FRAME_BYTES
    };
    let mut pcm = [0; MAX_PCM];
    loop {
        read_record(&mut socket, crypto, &mut pcm[..length])?;
        enqueue(&mic, pcm[..FRAME_BYTES].try_into().unwrap())?;
        if let Some(system) = &system {
            enqueue(system, pcm[FRAME_BYTES..].try_into().unwrap())?;
        }
    }
}

pub fn run(
    mut socket: TcpStream,
    initiator: bool,
    listen_port: u16,
    local_name: &str,
    commands: Receiver<Control>,
    mut emit: impl FnMut(Event),
) -> Result<()> {
    let result = run_session(
        &mut socket,
        initiator,
        listen_port,
        local_name,
        &commands,
        &mut emit,
    );
    // The UI can retain a duplicate descriptor for immediate cancellation.
    let _ = socket.shutdown(Shutdown::Both);
    result
}

fn run_session(
    socket: &mut TcpStream,
    initiator: bool,
    listen_port: u16,
    local_name: &str,
    commands: &Receiver<Control>,
    emit: &mut impl FnMut(Event),
) -> Result<()> {
    let (crypto, share_microphone, desktop) =
        pair(socket, initiator, listen_port, local_name, commands, emit)?;
    let crypto = Mutex::new(crypto);
    socket.set_read_timeout(Some(Duration::from_secs(15)))?;
    let sending = socket.try_clone()?;
    let receiving = socket.try_clone()?;
    let (audio, mic_input, mic_output, system_input, speaker_output) =
        audio::open(share_microphone, desktop).context("Opening Linux audio devices")?;
    emit(Event::Connected {
        sending: mic_input.is_some(),
        desktop,
    });
    thread::scope(|scope| {
        let (done, ended) = mpsc::channel();
        // Keep at most 60 ms per pipe. A stalled physical device must not accumulate
        // latency, stall the TCP reader, or block the other audio route.
        let (mic_tx, mic_rx) = mpsc::sync_channel(3);
        if let Some(pipe) = mic_input {
            let done = done.clone();
            scope.spawn(move || {
                let _ = done.send(capture(pipe, mic_tx));
            });
        }
        let system_rx = system_input.map(|pipe| {
            let (tx, rx) = mpsc::sync_channel(3);
            let done = done.clone();
            scope.spawn(move || {
                let _ = done.send(capture(pipe, tx));
            });
            rx
        });
        let (out_tx, out_rx) = mpsc::sync_channel(3);
        let playback_done = done.clone();
        scope.spawn(move || {
            let _ = playback_done.send(play(mic_output, out_rx));
        });
        let speaker_tx = speaker_output.map(|pipe| {
            let (tx, rx) = mpsc::sync_channel(3);
            let done = done.clone();
            scope.spawn(move || {
                let _ = done.send(play(pipe, rx));
            });
            tx
        });
        let sender_done = done.clone();
        let crypto = &crypto;
        scope.spawn(move || {
            let _ = sender_done.send(send_audio(sending, crypto, mic_rx, system_rx));
        });
        scope.spawn(move || {
            let _ = done.send(receive_audio(receiving, crypto, out_tx, speaker_tx));
        });
        let result = loop {
            if let Err(reason) = next_control(commands) {
                break Err(reason);
            }
            match ended.recv_timeout(POLL) {
                Ok(result) => break result,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    break Err(anyhow::anyhow!("Audio workers stopped"));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => (),
            }
        };
        let _ = socket.shutdown(Shutdown::Both);
        drop(audio); // Stops the audio subprocesses to release blocked pipe reads/writes before joining.
        result
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn sockets() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        (client, listener.accept().unwrap().0)
    }

    #[test]
    fn both_confirm_before_independently_routed_audio() {
        let (client, server) = sockets();
        let (server_tx, server_rx) = mpsc::channel();
        let (client_tx, client_rx) = mpsc::channel();
        let (events, seen) = mpsc::channel();
        let (client_ready, await_client) = mpsc::channel();
        let (server_ready, await_server) = mpsc::channel();
        thread::scope(|scope| {
            for (mut socket, initiator, controls, ready, wait_peer) in [
                (client, true, client_rx, client_ready, await_server),
                (server, false, server_rx, server_ready, await_client),
            ] {
                let events = events.clone();
                scope.spawn(move || {
                    let (crypto, sending, desktop) = pair(
                        &mut socket,
                        initiator,
                        if initiator { 50001 } else { 51117 },
                        if initiator { "Office" } else { "Studio" },
                        &controls,
                        &mut |event| {
                            if let Event::Paired { name, listen_port } = event {
                                assert_eq!(
                                    name.as_deref(),
                                    Some(if initiator { "Studio" } else { "Office" })
                                );
                                assert_eq!(
                                    listen_port,
                                    Some(if initiator { 51117 } else { 50001 })
                                );
                            } else {
                                events.send((initiator, event)).unwrap();
                            }
                        },
                    )
                    .unwrap();
                    assert_eq!(sending, initiator);
                    assert_eq!(
                        desktop,
                        if initiator {
                            DesktopMode::Send
                        } else {
                            DesktopMode::Play
                        }
                    );
                    events
                        .send((initiator, Event::Connected { sending, desktop }))
                        .unwrap();

                    let crypto = &Mutex::new(crypto);
                    let mono = [0x11; FRAME_BYTES];
                    // Distinct samples for left and right expose channel loss or swaps.
                    let stereo = std::array::from_fn(|i| [0x34, 0x12, 0x78, 0x56][i % 4]);
                    let (mic_tx, mic_rx) = mpsc::sync_channel(3);
                    let (system_tx, system_rx) = mpsc::sync_channel(3);
                    if sending {
                        mic_tx.send(mono).unwrap();
                    }
                    if desktop == DesktopMode::Send {
                        system_tx.send(stereo).unwrap();
                    }
                    let (to_mic, from_mic) = mpsc::sync_channel(3);
                    let (to_speakers, from_speakers) = mpsc::sync_channel(3);
                    socket
                        .set_read_timeout(Some(Duration::from_secs(3)))
                        .unwrap();
                    let sender_socket = socket.try_clone().unwrap();
                    let receiver_socket = socket.try_clone().unwrap();
                    thread::scope(|scope| {
                        scope.spawn(move || {
                            send_audio(
                                sender_socket,
                                crypto,
                                mic_rx,
                                (desktop == DesktopMode::Send).then_some(system_rx),
                            )
                        });
                        scope.spawn(move || {
                            receive_audio(
                                receiver_socket,
                                crypto,
                                to_mic,
                                (desktop == DesktopMode::Play).then_some(to_speakers),
                            )
                        });
                        let timeout = Duration::from_secs(3);
                        let got_mic = from_mic.recv_timeout(timeout).unwrap();
                        if initiator {
                            assert_eq!(got_mic, [0; FRAME_BYTES]);
                        } else {
                            assert_eq!(got_mic, mono);
                            assert_eq!(from_speakers.recv_timeout(timeout).unwrap(), stereo);
                        }
                        // Both peers must receive their first frame before teardown.
                        ready.send(()).unwrap();
                        let ready = wait_peer.recv_timeout(timeout);
                        socket.shutdown(Shutdown::Both).unwrap();
                        ready.unwrap();
                    });
                });
            }
            let next = || seen.recv_timeout(Duration::from_secs(3)).unwrap();
            assert!(matches!(next(), (false, Event::Incoming)));
            assert!(seen.recv_timeout(POLL).is_err());
            server_tx.send(Control::Accept).unwrap();
            let (_, Event::Verify(first)) = next() else {
                panic!("expected pairing code")
            };
            let (_, Event::Verify(second)) = next() else {
                panic!("expected pairing code")
            };
            assert_eq!(first, second);
            client_tx
                .send(Control::Confirm {
                    share_microphone: true,
                    desktop: DesktopMode::Send,
                })
                .unwrap();
            assert!(seen.recv_timeout(POLL * 2).is_err());
            server_tx
                .send(Control::Confirm {
                    share_microphone: false,
                    desktop: DesktopMode::Play,
                })
                .unwrap();
            assert!(matches!(next(), (_, Event::Connected { .. })));
            assert!(matches!(next(), (_, Event::Connected { .. })));
        });
    }

    #[test]
    fn system_audio_requires_complementary_choices() {
        use DesktopMode::{Off, Play, Send};
        for local in [Off, Send, Play] {
            for remote in [Off, Send, Play] {
                let expected = match (local, remote) {
                    (Send, Play) => Send,
                    (Play, Send) => Play,
                    _ => Off,
                };
                assert_eq!(negotiated(local, remote), expected);
            }
        }
    }

    #[test]
    fn old_microphone_only_initiator_can_still_send_audio() {
        let (mut client, mut server) = sockets();
        let (commands, controls) = mpsc::channel();
        thread::scope(|scope| {
            scope.spawn(move || {
                let (crypto, sending, mode) = pair(
                    &mut server,
                    false,
                    45000,
                    "Studio",
                    &controls,
                    &mut |event| {
                        commands
                            .send(match event {
                                Event::Incoming => Control::Accept,
                                Event::Verify(_) => Control::Confirm {
                                    share_microphone: false,
                                    desktop: DesktopMode::Play,
                                },
                                Event::Paired {
                                    name: None,
                                    listen_port: None,
                                } => return,
                                _ => unreachable!(),
                            })
                            .unwrap();
                    },
                )
                .unwrap();
                assert!(!sending);
                assert_eq!(mode, DesktopMode::Off);
                let mut pcm = [0; FRAME_BYTES];
                read_record(&mut server, &Mutex::new(crypto), &mut pcm).unwrap();
                assert_eq!(pcm, [42; FRAME_BYTES]);
            });
            // Reproduce the v1 client's exact preamble, prologue and wire sizes.
            client
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            client.write_all(LEGACY_MAGIC).unwrap();
            let mut answer = [0];
            client.read_exact(&mut answer).unwrap();
            assert_eq!(answer, [1]);
            let builder = Builder::new("Noise_XX_25519_ChaChaPoly_BLAKE2s".parse().unwrap())
                .prologue(LEGACY_MAGIC)
                .unwrap();
            let key = builder.generate_keypair().unwrap();
            let mut handshake = builder
                .local_private_key(&key.private)
                .unwrap()
                .build_initiator()
                .unwrap();
            let mut record = [0; 96];
            let size = handshake.write_message(&[], &mut record).unwrap();
            client.write_all(&record[..size]).unwrap();
            client.read_exact(&mut record).unwrap();
            handshake.read_message(&record, &mut []).unwrap();
            let size = handshake.write_message(&[], &mut record).unwrap();
            client.write_all(&record[..size]).unwrap();
            let mut crypto = handshake.into_transport_mode().unwrap();
            let mut confirmation = [0; 1 + TAG_BYTES];
            crypto.write_message(&[1], &mut confirmation).unwrap();
            client.write_all(&confirmation).unwrap();
            client.read_exact(&mut confirmation).unwrap();
            crypto.read_message(&confirmation, &mut answer).unwrap();
            assert_eq!(answer, [1]);
            let mut record = [0; FRAME_BYTES + TAG_BYTES];
            crypto
                .write_message(&[42; FRAME_BYTES], &mut record)
                .unwrap();
            client.write_all(&record).unwrap();
        });
    }

    #[test]
    fn metadata_bounds_and_absent_values() {
        let payload = metadata(60001, &("Desk\n".to_owned() + &"a".repeat(90)));
        let Event::Paired { name, listen_port } = peer_metadata(&payload).unwrap() else {
            unreachable!()
        };
        assert_eq!(listen_port, Some(60001));
        let name = name.unwrap();
        assert_eq!(name.len(), 63);
        assert!(name.starts_with("Deska"));
        assert!(matches!(
            peer_metadata(&metadata(0, " ")).unwrap(),
            Event::Paired {
                name: None,
                listen_port: None
            }
        ));
        let mut malformed = payload;
        malformed[2] = 64;
        assert!(peer_metadata(&malformed).is_err());
    }

    #[test]
    fn v2_listener_accepts_one_compatible_retry() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        thread::scope(|scope| {
            scope.spawn(move || {
                let (mut probe, _) = listener.accept().unwrap();
                let mut header = [0; MAGIC.len()];
                probe.read_exact(&mut header).unwrap();
                assert_eq!(header, MAGIC);
                drop(probe); // v2 rejects v3 without prompting.
                let (mut peer, _) = listener.accept().unwrap();
                peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                assert_eq!(peer.peek(&mut header).unwrap(), header.len());
                assert_eq!(header, V2_MAGIC);
                let (tx, rx) = mpsc::channel();
                let (_, _, mode) =
                    pair(
                        &mut peer,
                        false,
                        50001,
                        "Older",
                        &rx,
                        &mut |event| match event {
                            Event::Incoming => tx.send(Control::Accept).unwrap(),
                            Event::Verify(_) => tx
                                .send(Control::Confirm {
                                    share_microphone: false,
                                    desktop: DesktopMode::Send,
                                })
                                .unwrap(),
                            Event::Paired {
                                name: None,
                                listen_port: None,
                            } => (),
                            _ => unreachable!(),
                        },
                    )
                    .unwrap();
                assert_eq!(mode, DesktopMode::Send);
            });
            let (tx, rx) = mpsc::channel();
            let mut paired = false;
            let (_, _, mode) = pair(
                &mut client,
                true,
                50002,
                "Newer",
                &rx,
                &mut |event| match event {
                    Event::Verify(_) => tx
                        .send(Control::Confirm {
                            share_microphone: false,
                            desktop: DesktopMode::Play,
                        })
                        .unwrap(),
                    Event::Paired {
                        name: None,
                        listen_port: None,
                    } => paired = true,
                    _ => unreachable!(),
                },
            )
            .unwrap();
            assert!(paired);
            assert_eq!(mode, DesktopMode::Play);
        });
    }

    #[test]
    fn capability_ack_then_close_or_decline_never_retries() {
        for decline in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let (mut server, _) = listener.accept().unwrap();
            thread::scope(|scope| {
                scope.spawn(move || {
                    let mut header = [0; MAGIC.len()];
                    server.read_exact(&mut header).unwrap();
                    assert_eq!(header, MAGIC);
                    server.write_all(&[CAPABILITY_ACK]).unwrap();
                    if decline {
                        server.write_all(&[0]).unwrap();
                    }
                });
                let (_tx, rx) = mpsc::channel();
                assert!(pair(&mut client, true, 0, "", &rx, &mut |_| unreachable!()).is_err());
            });
            listener.set_nonblocking(true).unwrap();
            assert_eq!(
                listener.accept().unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
        }
    }

    #[test]
    fn declined_request_never_exchanges_keys() {
        let (mut client, mut server) = sockets();
        let (commands, controls) = mpsc::channel();
        thread::scope(|scope| {
            scope.spawn(move || {
                let result = pair(
                    &mut server,
                    false,
                    45000,
                    "Studio",
                    &controls,
                    &mut |event| {
                        assert!(matches!(event, Event::Incoming));
                        commands.send(Control::Cancel).unwrap();
                    },
                );
                assert!(result.is_err());
            });
            client.write_all(MAGIC).unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut response = Vec::new();
            client.read_to_end(&mut response).unwrap();
            assert_eq!(response, [CAPABILITY_ACK, 0]);
        });
    }
}
