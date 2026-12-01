use std::io;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

/// One 20 ms frame of 48 kHz mono signed 16-bit little-endian PCM.
pub const FRAME_BYTES: usize = 1_920;
/// Same duration with interleaved left and right channels.
pub const SYSTEM_FRAME_BYTES: usize = FRAME_BYTES * 2;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DesktopMode {
    Off,
    Send,
    Play,
}

const SOURCE_NAME: &str = "micshare_remote";

fn pactl(args: &[&str]) -> io::Result<String> {
    let output = Command::new("pactl")
        .args(args)
        .env("LC_ALL", "C")
        .output()
        .map_err(|error| io::Error::other(format!("Could not run pactl: {error}")))?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "pactl {}: {}",
            args[0],
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn capture_source<'a>(sources: &'a str, default: &str) -> Option<&'a str> {
    let mut inputs = sources
        .lines()
        .filter_map(|row| row.split('\t').nth(1))
        .filter(|name| !name.ends_with(".monitor") && !name.starts_with("micshare_"));
    inputs
        .clone()
        .find(|name| *name == default)
        .or_else(|| inputs.next())
}

fn pacat(mode: &str, device: &str, name: &str, stereo: bool) -> Command {
    let mut cmd = Command::new("pacat");
    cmd.args([
        mode,
        "--raw",
        "--format=s16le",
        "--rate=48000",
        if stereo {
            "--channels=2"
        } else {
            "--channels=1"
        },
        if stereo {
            "--channel-map=front-left,front-right"
        } else {
            "--channel-map=mono"
        },
        "--latency-msec=40",
        "--process-time-msec=20",
        "--client-name=Microphone Share",
        "--stream-name",
        name,
        "--device",
        device,
    ]);
    cmd
}

#[derive(Default)]
pub struct Audio {
    children: Vec<Child>,
    modules: Vec<u32>,
}

// Session guard, local mic, peer mic, outgoing desktop, incoming desktop.
type Streams = (
    Audio,
    Option<ChildStdout>,
    ChildStdin,
    Option<ChildStdout>,
    Option<ChildStdin>,
);

/// Keep the guard alive while using the pipes. Dropping it unblocks the audio workers.
pub fn open(share_microphone: bool, desktop: DesktopMode) -> io::Result<Streams> {
    // Resolve the original devices before publishing our own.
    let input = if share_microphone {
        let sources = pactl(&["list", "short", "sources"])?;
        let default = pactl(&["get-default-source"]).unwrap_or_default();
        capture_source(&sources, &default).map(str::to_owned)
    } else {
        None
    };
    let speaker = if desktop == DesktopMode::Play {
        let sink = pactl(&["get-default-sink"])?;
        if sink.is_empty() || sink.starts_with("micshare_") || sink == "auto_null" {
            return Err(io::Error::other(
                "Select a local speaker or headphones in sound settings before playing computer audio",
            ));
        }
        Some(sink)
    } else {
        None
    };

    let mut audio = Audio::default();
    let outgoing = if desktop == DesktopMode::Send {
        let remote_sink = format!("micshare_speakers_{}", std::process::id());
        audio.null_sink(&remote_sink, "Remote Speakers", true)?;
        Some(audio.record(
            &format!("{remote_sink}.monitor"),
            "Computer audio to peer",
            true,
        )?)
    } else {
        None
    };
    let sink = format!("micshare_feed_{}", std::process::id());
    audio.null_sink(&sink, "Microphone Share Feed", false)?;
    audio.remap_source(&format!("{sink}.monitor"), SOURCE_NAME, "Shared Microphone")?;
    let writer = audio.play(&sink, "Peer microphone", false)?;
    let reader = if let Some(input) = input {
        // Both PulseAudio and WirePlumber can move even explicitly targeted clients
        // off a former default. Record a dedicated alias so selecting Shared
        // Microphone as the new default cannot feed the peer's audio back to them.
        let local = format!("micshare_input_{}", std::process::id());
        audio.remap_source(&input, &local, "Microphone Share Capture")?;
        Some(audio.record(&local, "Local microphone", false)?)
    } else {
        None
    };
    let incoming = speaker
        .as_deref()
        .map(|name| audio.play(name, "Peer computer audio", true))
        .transpose()?;
    Ok((audio, reader, writer, outgoing, incoming))
}

impl Audio {
    fn record(&mut self, device: &str, name: &str, stereo: bool) -> io::Result<ChildStdout> {
        let mut child = pacat("--record", device, name, stereo)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|error| {
                io::Error::other(format!("Could not record {name} with pacat: {error}"))
            })?;
        let reader = child.stdout.take().expect("piped capture stdout");
        self.children.push(child);
        Ok(reader)
    }

    fn play(&mut self, device: &str, name: &str, stereo: bool) -> io::Result<ChildStdin> {
        let mut child = pacat("--playback", device, name, stereo)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .map_err(|error| {
                io::Error::other(format!("Could not play {name} with pacat: {error}"))
            })?;
        let writer = child.stdin.take().expect("piped playback stdin");
        self.children.push(child);
        Ok(writer)
    }

    fn remap_source(&mut self, master: &str, name: &str, description: &str) -> io::Result<()> {
        self.load(&[
            "load-module",
            "module-remap-source",
            &format!("master={master}"),
            &format!("source_name={name}"),
            "channels=1",
            "channel_map=mono",
            "rate=48000",
            "format=s16le",
            &format!("source_properties=\"device.description='{description}' device.icon_name=audio-input-microphone priority.session=1\""),
        ])
    }

    fn null_sink(&mut self, name: &str, description: &str, stereo: bool) -> io::Result<()> {
        self.load(&[
            "load-module",
            "module-null-sink",
            &format!("sink_name={name}"),
            if stereo { "channels=2" } else { "channels=1" },
            if stereo { "channel_map=front-left,front-right" } else { "channel_map=mono" },
            "rate=48000",
            "format=s16le",
            &format!("sink_properties=\"device.description='{description}' device.class=abstract priority.session=1\""),
        ])
    }

    fn load(&mut self, args: &[&str]) -> io::Result<()> {
        let id = pactl(args)?
            .parse()
            .map_err(|_| io::Error::other("Audio server returned an invalid module ID"))?;
        self.modules.push(id);
        Ok(())
    }
}

impl Drop for Audio {
    fn drop(&mut self) {
        for child in &mut self.children {
            let _ = child.kill();
            let _ = child.wait();
        }
        // Remove the remapped source before its backing sink, also on partial startup.
        for id in self.modules.iter().rev() {
            if let Err(error) = pactl(&["unload-module", &id.to_string()]) {
                eprintln!("{error}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_local_input_even_when_virtual_microphone_is_default() {
        let sources =
            "1\tmicshare_feed_42.monitor\tx\n2\tmicshare_remote\tx\n3\tusb_mic\tx\n4\twebcam\tx";
        assert_eq!(capture_source(sources, "micshare_remote"), Some("usb_mic"));
        assert_eq!(capture_source(sources, "webcam"), Some("webcam"));
        assert_eq!(
            capture_source("1\toutput.monitor\tx", "output.monitor"),
            None
        );
    }
}
