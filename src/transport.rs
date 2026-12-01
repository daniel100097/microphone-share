use std::{
    io::{self, Read, Write},
    net::{Shutdown, TcpStream},
    sync::{
        Mutex,
        mpsc::{self, Receiver, TryRecvError},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use snow::{Builder, TransportState};

use crate::audio::{self, FRAME_BYTES};

const MAGIC: &[u8] = b"MICSHARE\x01";
const POLL: Duration = Duration::from_millis(100);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(8);
const CONSENT_TIMEOUT: Duration = Duration::from_secs(120);
const TAG_BYTES: usize = 16;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Control {
    Accept,
    Confirm { share_microphone: bool },
    Cancel,
}

#[derive(Debug)]
pub enum Event {
    Incoming,
    Verify(String),
    Connected { sending: bool },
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
        Ok(0) => bail!("Peer disconnected"),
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

fn verify(
    socket: &mut TcpStream,
    crypto: &mut TransportState,
    commands: &Receiver<Control>,
) -> Result<bool> {
    let deadline = Instant::now() + CONSENT_TIMEOUT;
    let mut local_choice = None;
    let mut remote = false;
    let mut record = [0; 1 + TAG_BYTES];
    let mut filled = 0;
    loop {
        ensure!(Instant::now() < deadline, "Pairing confirmation expired");
        if let Some(Control::Confirm { share_microphone }) = next_control(commands)?
            && local_choice.is_none()
        {
            let mut confirmation = [0; 1 + TAG_BYTES];
            crypto.write_message(&[1], &mut confirmation)?;
            socket.write_all(&confirmation)?;
            local_choice = Some(share_microphone);
        }
        if !remote {
            filled += read_part(socket, &mut record[filled..])?;
            if filled == record.len() {
                let mut answer = [0];
                crypto.read_message(&record, &mut answer)?;
                ensure!(answer == [1], "Peer declined pairing");
                remote = true;
            }
        }
        if remote {
            if let Some(share_microphone) = local_choice {
                return Ok(share_microphone);
            }
            ensure!(
                read_part(socket, &mut [0])? == 0,
                "Unexpected audio before confirmation"
            );
        }
    }
}

fn pair(
    socket: &mut TcpStream,
    initiator: bool,
    commands: &Receiver<Control>,
    emit: &mut impl FnMut(Event),
) -> Result<(TransportState, bool)> {
    socket.set_nodelay(true)?;
    socket.set_read_timeout(Some(POLL))?;
    socket.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;
    if initiator {
        socket.write_all(MAGIC)?;
        let mut reply = [0];
        read_until(
            socket,
            &mut reply,
            Instant::now() + CONSENT_TIMEOUT,
            commands,
        )?;
        ensure!(reply == [1], "Peer declined the connection");
    } else {
        let mut header = [0; MAGIC.len()];
        read_until(
            socket,
            &mut header,
            Instant::now() + HANDSHAKE_TIMEOUT,
            commands,
        )?;
        ensure!(header == MAGIC, "Incompatible connection request");
        emit(Event::Incoming);
        if let Err(reason) = wait_for_accept(socket, commands) {
            let _ = socket.write_all(&[0]);
            return Err(reason);
        }
        socket.write_all(&[1])?;
    }

    // XX authenticates possession of fresh per-session keys. The users authenticate
    // the two machines by comparing the transcript over an independent channel.
    let builder = Builder::new("Noise_XX_25519_ChaChaPoly_BLAKE2s".parse()?).prologue(MAGIC)?;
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
    let share_microphone = verify(socket, &mut crypto, commands)?;
    Ok((crypto, share_microphone))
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

fn send_audio(
    mut socket: TcpStream,
    crypto: &Mutex<TransportState>,
    mut capture: Option<impl Read>,
) -> Result<()> {
    let mut pcm = [0; FRAME_BYTES];
    let mut record = [0; FRAME_BYTES + TAG_BYTES];
    loop {
        if let Some(input) = &mut capture {
            input
                .read_exact(&mut pcm)
                .context("Reading local microphone")?;
        } else {
            // Keep the stream clocked on a machine that only receives audio.
            thread::sleep(Duration::from_millis(20));
        }
        crypto.lock().unwrap().write_message(&pcm, &mut record)?;
        socket.write_all(&record).map_err(audio_socket_error)?;
    }
}

fn receive_audio(
    mut socket: TcpStream,
    crypto: &Mutex<TransportState>,
    mut playback: impl Write,
) -> Result<()> {
    let mut pcm = [0; FRAME_BYTES];
    let mut record = [0; FRAME_BYTES + TAG_BYTES];
    loop {
        socket.read_exact(&mut record).map_err(audio_socket_error)?;
        crypto.lock().unwrap().read_message(&record, &mut pcm)?;
        playback
            .write_all(&pcm)
            .context("Writing to the virtual microphone")?;
    }
}

pub fn run(
    mut socket: TcpStream,
    initiator: bool,
    commands: Receiver<Control>,
    mut emit: impl FnMut(Event),
) -> Result<()> {
    let result = run_session(&mut socket, initiator, &commands, &mut emit);
    // The UI can retain a duplicate descriptor for immediate cancellation.
    let _ = socket.shutdown(Shutdown::Both);
    result
}

fn run_session(
    socket: &mut TcpStream,
    initiator: bool,
    commands: &Receiver<Control>,
    emit: &mut impl FnMut(Event),
) -> Result<()> {
    let (crypto, share_microphone) = pair(socket, initiator, commands, emit)?;
    let crypto = Mutex::new(crypto);
    socket.set_read_timeout(Some(Duration::from_secs(15)))?;
    let sending = socket.try_clone()?;
    let receiving = socket.try_clone()?;
    let (audio, capture, playback) =
        audio::open(share_microphone).context("Opening Linux audio devices")?;
    emit(Event::Connected {
        sending: capture.is_some(),
    });
    thread::scope(|scope| {
        let (done, ended) = mpsc::channel();
        let sender_done = done.clone();
        let crypto = &crypto;
        scope.spawn(move || {
            let _ = sender_done.send(send_audio(sending, crypto, capture));
        });
        scope.spawn(move || {
            let _ = done.send(receive_audio(receiving, crypto, playback));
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
    fn both_users_confirm_before_bidirectional_audio() {
        let (client, server) = sockets();
        let (server_tx, server_rx) = mpsc::channel();
        let (client_tx, client_rx) = mpsc::channel();
        let (events, seen) = mpsc::channel();
        thread::scope(|scope| {
            for (mut socket, initiator, controls) in
                [(client, true, client_rx), (server, false, server_rx)]
            {
                let events = events.clone();
                scope.spawn(move || {
                    let (crypto, share_microphone) =
                        pair(&mut socket, initiator, &controls, &mut |event| {
                            events.send((initiator, event)).unwrap();
                        })
                        .unwrap();
                    assert_eq!(share_microphone, initiator);
                    events
                        .send((
                            initiator,
                            Event::Connected {
                                sending: share_microphone,
                            },
                        ))
                        .unwrap();
                    let crypto = Mutex::new(crypto);
                    let frame = [initiator as u8; FRAME_BYTES];
                    // Send one frame through the production worker, then simulate capture EOF.
                    let sent =
                        send_audio(socket.try_clone().unwrap(), &crypto, Some(frame.as_slice()));
                    assert!(sent.is_err());
                    socket.shutdown(Shutdown::Write).unwrap();
                    let mut pcm = Vec::new();
                    assert!(receive_audio(socket, &crypto, &mut pcm).is_err());
                    assert_eq!(pcm, [(!initiator) as u8; FRAME_BYTES]);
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
                })
                .unwrap();
            assert!(seen.recv_timeout(POLL * 2).is_err());
            server_tx
                .send(Control::Confirm {
                    share_microphone: false,
                })
                .unwrap();
            assert!(matches!(next(), (_, Event::Connected { .. })));
            assert!(matches!(next(), (_, Event::Connected { .. })));
        });
    }

    #[test]
    fn declined_request_never_exchanges_keys() {
        let (mut client, mut server) = sockets();
        let (commands, controls) = mpsc::channel();
        thread::scope(|scope| {
            scope.spawn(move || {
                let result = pair(&mut server, false, &controls, &mut |event| {
                    assert!(matches!(event, Event::Incoming));
                    commands.send(Control::Cancel).unwrap();
                });
                assert!(result.is_err());
            });
            client.write_all(MAGIC).unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut response = Vec::new();
            client.read_to_end(&mut response).unwrap();
            assert_eq!(response, [0]);
        });
    }
}
